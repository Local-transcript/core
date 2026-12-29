//! Google OAuth 2.0 (loopback + PKCE) and authenticated Google API client.
//!
//! Tokens and client secrets are stored encrypted in `settings.enc` under `google-auth`
//! and never leave the core over IPC. Every outbound request enforces HTTPS + host
//! allowlisting, disables redirects, and records an entry in `network-log` first.
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chacha20poly1305::aead::{rand_core::RngCore, OsRng};
use ltc_protocol::{codes, RpcError};
use reqwest::blocking::Client;
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, Mutex};
use url::Url;

use crate::core::{blocking, Core};
use crate::obsidian::sha256_bytes;
use crate::recording::now_ms;

pub(crate) use reqwest::Method as HttpMethod;

pub(crate) const GOOGLE_AUTH_KEY: &str = "google-auth";

const DEFAULT_AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const DEFAULT_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const DEFAULT_REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const DEFAULT_USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";
pub(crate) const DEFAULT_CALENDAR_API_BASE: &str = "https://www.googleapis.com/calendar/v3";
pub(crate) const DEFAULT_GMAIL_API_BASE: &str = "https://gmail.googleapis.com/gmail/v1";

const AUTH_TIMEOUT: Duration = Duration::from_secs(180);
const REFRESH_SKEW_MS: i64 = 60_000;
const MAX_RESPONSE_BODY: u64 = 8 * 1024 * 1024;
const MAX_CALLBACK_REQ: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GoogleScope {
    Calendar,
    Gmail,
}

impl GoogleScope {
    pub fn oauth_scopes(self) -> &'static [&'static str] {
        match self {
            Self::Calendar => &[
                "https://www.googleapis.com/auth/calendar.events",
                "https://www.googleapis.com/auth/calendar.readonly",
            ],
            Self::Gmail => &["https://www.googleapis.com/auth/gmail.compose"],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Calendar => "Google Calendar",
            Self::Gmail => "Gmail",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct GoogleAuthRecord {
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default)]
    pub scopes: Vec<GoogleScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connected_at: Option<i64>,
}

impl GoogleAuthRecord {
    fn is_connected(&self) -> bool {
        self.access_token.as_deref().is_some_and(|s| !s.is_empty())
            || self.refresh_token.as_deref().is_some_and(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleStatus {
    pub connected: bool,
    pub pending: bool,
    pub email: Option<String>,
    pub scopes: Vec<GoogleScope>,
    pub has_client_id: bool,
    pub client_id: String,
    pub has_client_secret: bool,
    pub expires_at_ms: Option<i64>,
    pub last_error: Option<String>,
}

#[derive(Default)]
pub(crate) enum AuthFlowState {
    #[default]
    Idle,
    AwaitingCallback {
        state: String,
        cancel_tx: Option<oneshot::Sender<()>>,
    },
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct TestGoogleEndpoints {
    pub auth_url: String,
    pub token_url: String,
    pub revoke_url: String,
    pub userinfo_url: String,
    pub calendar_api_base: String,
    pub gmail_api_base: String,
    pub timeout: Duration,
}

#[derive(Default)]
pub(crate) struct GoogleState {
    pub(crate) flow: Mutex<AuthFlowState>,
    pub(crate) last_error: Mutex<Option<String>>,
    pub(crate) refresh_lock: Mutex<()>,
    #[cfg(test)]
    pub(crate) test_endpoints: std::sync::Mutex<Option<TestGoogleEndpoints>>,
}

#[derive(Debug, Clone)]
pub(crate) struct GoogleHttpResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    id_token: Option<String>,
}

fn random_base64url(num_bytes: usize) -> String {
    let mut buf = vec![0u8; num_bytes];
    OsRng.fill_bytes(&mut buf);
    URL_SAFE_NO_PAD.encode(&buf)
}

pub(crate) fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(sha256_bytes(verifier.as_bytes()))
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn email_from_id_token(id_token: &str) -> Option<String> {
    let mut parts = id_token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    claims
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn scope_string(scopes: &[GoogleScope]) -> String {
    let mut out = vec!["openid", "email"];
    for scope in scopes {
        for s in scope.oauth_scopes() {
            if !out.contains(s) {
                out.push(s);
            }
        }
    }
    out.join(" ")
}

fn parse_scopes(params: &Value) -> Result<Vec<GoogleScope>, RpcError> {
    let Some(raw) = params.get("scopes").filter(|v| !v.is_null()) else {
        return Ok(vec![GoogleScope::Calendar, GoogleScope::Gmail]);
    };
    let Some(arr) = raw.as_array() else {
        return Err(RpcError::new(codes::INVALID_PARAMS, "scopes must be an array"));
    };
    if arr.is_empty() {
        return Err(RpcError::new(codes::INVALID_PARAMS, "scopes must not be empty"));
    }
    let mut out = Vec::new();
    for item in arr {
        let scope: GoogleScope = serde_json::from_value(item.clone())
            .map_err(|_| RpcError::new(codes::INVALID_PARAMS, "scopes entries must be \"calendar\" or \"gmail\""))?;
        if !out.contains(&scope) {
            out.push(scope);
        }
    }
    Ok(out)
}

fn http_client() -> Result<Client, String> {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("Could not initialize Google HTTP client: {e}"))
}

fn read_response_body(resp: reqwest::blocking::Response) -> Result<GoogleHttpResponse, String> {
    let status = resp.status().as_u16();
    let mut buf = Vec::new();
    resp.take(MAX_RESPONSE_BODY + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Could not read Google response: {e}"))?;
    if buf.len() as u64 > MAX_RESPONSE_BODY {
        return Err("Google response exceeded maximum size.".into());
    }
    Ok(GoogleHttpResponse { status, body: String::from_utf8_lossy(&buf).into_owned() })
}

fn send_form_post(url: String, form: Vec<(String, String)>) -> Result<GoogleHttpResponse, String> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .finish();
    let client = http_client()?;
    let resp = client
        .post(&url)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .map_err(|e| format!("Google request failed: {e}"))?;
    read_response_body(resp)
}

fn send_bearer_request(method: HttpMethod, url: String, token: String, json_body: Option<String>) -> Result<GoogleHttpResponse, String> {
    let client = http_client()?;
    let mut headers = HeaderMap::new();
    let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| "Invalid Google access token.".to_string())?;
    auth.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, auth);
    let mut req = client.request(method, &url).headers(headers);
    if let Some(body) = json_body {
        req = req.header(header::CONTENT_TYPE, "application/json").body(body);
    }
    let resp = req.send().map_err(|e| format!("Google API request failed: {e}"))?;
    read_response_body(resp)
}

fn html_response(status_line: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status_line}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Cache-Control: no-store\r\n\
         Content-Security-Policy: default-src 'none'\r\n\
         Connection: close\r\n\
         Content-Length: {}\r\n\r\n{}",
        body.len(),
        body
    )
}

async fn write_html(stream: &mut tokio::net::TcpStream, status_line: &str, title: &str, message: &str) {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title></head>\
         <body><h1>{title}</h1><p>{message}</p></body></html>"
    );
    let resp = html_response(status_line, &body);
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn read_callback_target(stream: &mut tokio::net::TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let read_res = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= MAX_CALLBACK_REQ {
                break;
            }
        }
        Some(())
    })
    .await;
    if read_res.ok().flatten().is_none() || buf.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(&buf);
    let first_line = text.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    if method != "GET" {
        return None;
    }
    Some(target.to_string())
}

impl Core {
    #[cfg(test)]
    pub(crate) fn set_google_test_endpoints(&self, endpoints: TestGoogleEndpoints) {
        *crate::util::lock(&self.google.test_endpoints) = Some(endpoints);
    }

    fn google_auth_url(&self) -> String {
        #[cfg(test)]
        if let Some(ep) = crate::util::lock(&self.google.test_endpoints).as_ref() {
            return ep.auth_url.clone();
        }
        DEFAULT_AUTH_URL.into()
    }

    fn google_token_url(&self) -> String {
        #[cfg(test)]
        if let Some(ep) = crate::util::lock(&self.google.test_endpoints).as_ref() {
            return ep.token_url.clone();
        }
        DEFAULT_TOKEN_URL.into()
    }

    fn google_revoke_url(&self) -> String {
        #[cfg(test)]
        if let Some(ep) = crate::util::lock(&self.google.test_endpoints).as_ref() {
            return ep.revoke_url.clone();
        }
        DEFAULT_REVOKE_URL.into()
    }

    fn google_userinfo_url(&self) -> String {
        #[cfg(test)]
        if let Some(ep) = crate::util::lock(&self.google.test_endpoints).as_ref() {
            return ep.userinfo_url.clone();
        }
        DEFAULT_USERINFO_URL.into()
    }

    pub(crate) fn google_calendar_api_base(&self) -> String {
        #[cfg(test)]
        if let Some(ep) = crate::util::lock(&self.google.test_endpoints).as_ref() {
            return ep.calendar_api_base.clone();
        }
        DEFAULT_CALENDAR_API_BASE.into()
    }

    pub(crate) fn google_gmail_api_base(&self) -> String {
        #[cfg(test)]
        if let Some(ep) = crate::util::lock(&self.google.test_endpoints).as_ref() {
            return ep.gmail_api_base.clone();
        }
        DEFAULT_GMAIL_API_BASE.into()
    }

    fn google_auth_timeout(&self) -> Duration {
        #[cfg(test)]
        if let Some(ep) = crate::util::lock(&self.google.test_endpoints).as_ref() {
            return ep.timeout;
        }
        AUTH_TIMEOUT
    }

    fn validate_google_api_url(&self, raw: &str) -> Result<Url, RpcError> {
        let url = Url::parse(raw).map_err(|_| RpcError::failed("Invalid Google API URL."))?;
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(RpcError::failed("Invalid Google API URL."));
        }
        let host = url.host_str().unwrap_or_default();
        if url.scheme() == "https" && matches!(host, "www.googleapis.com" | "gmail.googleapis.com") {
            return Ok(url);
        }
        #[cfg(test)]
        if let Some(ep) = crate::util::lock(&self.google.test_endpoints).as_ref() {
            let allowed = [&ep.calendar_api_base, &ep.gmail_api_base];
            for base in allowed {
                if let Ok(b) = Url::parse(base) {
                    if b.scheme() == url.scheme() && b.host_str() == url.host_str() && b.port_or_known_default() == url.port_or_known_default() {
                        return Ok(url);
                    }
                }
            }
        }
        Err(RpcError::failed("Refusing request to non-Google host."))
    }

    async fn load_google_record(&self) -> GoogleAuthRecord {
        let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
        tokio::task::spawn_blocking(move || {
            let map = crate::settings::load(&dir, &key);
            map.get(GOOGLE_AUTH_KEY)
                .and_then(|v| serde_json::from_value::<GoogleAuthRecord>(v.clone()).ok())
                .unwrap_or_default()
        })
        .await
        .unwrap_or_default()
    }

    async fn save_google_record(&self, record: &GoogleAuthRecord) -> Result<(), RpcError> {
        let val = serde_json::to_value(record).map_err(|e| RpcError::failed(format!("Could not encode Google auth: {e}")))?;
        let (dir, key) = (self.ctx.user_dir.clone(), self.engine.config.secret_key);
        blocking(move || crate::settings::set(&dir, &key, GOOGLE_AUTH_KEY, val)).await
    }

    pub(crate) async fn google_status(&self) -> GoogleStatus {
        let record = self.load_google_record().await;
        let pending = matches!(*self.google.flow.lock().await, AuthFlowState::AwaitingCallback { .. });
        let last_error = self.google.last_error.lock().await.clone();
        let connected = record.is_connected();
        GoogleStatus {
            connected,
            pending,
            email: if connected { record.email } else { None },
            scopes: if connected { record.scopes } else { Vec::new() },
            has_client_id: !record.client_id.trim().is_empty(),
            client_id: record.client_id,
            has_client_secret: record.client_secret.as_deref().is_some_and(|s| !s.is_empty()),
            expires_at_ms: if connected { record.expires_at_ms } else { None },
            last_error,
        }
    }

    async fn emit_google_changed(&self) -> GoogleStatus {
        let status = self.google_status().await;
        self.emit("google.changed", serde_json::to_value(&status).unwrap_or_default());
        status
    }

    pub(crate) async fn google_has_scope(&self, scope: GoogleScope) -> bool {
        let record = self.load_google_record().await;
        record.is_connected() && record.scopes.contains(&scope)
    }

    pub(crate) async fn google_connected_email(&self) -> Option<String> {
        let record = self.load_google_record().await;
        if record.is_connected() {
            record.email
        } else {
            None
        }
    }

    async fn cancel_pending_flow(&self) -> bool {
        let mut flow = self.google.flow.lock().await;
        match std::mem::replace(&mut *flow, AuthFlowState::Idle) {
            AuthFlowState::AwaitingCallback { cancel_tx, .. } => {
                if let Some(tx) = cancel_tx {
                    let _ = tx.send(());
                }
                true
            }
            AuthFlowState::Idle => false,
        }
    }

    async fn clear_flow_if_state(&self, expected_state: &str) -> bool {
        let mut flow = self.google.flow.lock().await;
        if matches!(&*flow, AuthFlowState::AwaitingCallback { state, .. } if ct_eq(state, expected_state)) {
            *flow = AuthFlowState::Idle;
            true
        } else {
            false
        }
    }

    async fn refresh_access_token(&self, force: bool) -> Result<String, RpcError> {
        let _guard = self.google.refresh_lock.lock().await;
        let mut record = self.load_google_record().await;
        let now = now_ms() as i64;
        if !force {
            if let (Some(token), Some(exp)) = (&record.access_token, record.expires_at_ms) {
                if !token.is_empty() && exp - now > REFRESH_SKEW_MS {
                    return Ok(token.clone());
                }
            }
        }
        let refresh_token = record
            .refresh_token
            .clone()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RpcError::failed("Google access token expired and no refresh token is stored. Please sign in again."))?;
        let client_id = record.client_id.trim().to_string();
        if client_id.is_empty() {
            return Err(RpcError::failed("Google OAuth client ID is not configured."));
        }
        let token_url = self.google_token_url();
        self.note_first(&token_url, "Refreshed Google access token", "OAuth refresh token").await?;
        let mut form = vec![
            ("grant_type".into(), "refresh_token".into()),
            ("refresh_token".into(), refresh_token),
            ("client_id".into(), client_id),
        ];
        if let Some(secret) = record.client_secret.as_deref().filter(|s| !s.is_empty()) {
            form.push(("client_secret".into(), secret.to_string()));
        }
        let resp = blocking(move || send_form_post(token_url, form)).await?;
        if !(200..300).contains(&resp.status) {
            return Err(RpcError::failed(format!("Google token refresh failed (HTTP {}). Please sign in again.", resp.status)));
        }
        let parsed: TokenResponse = serde_json::from_str(&resp.body)
            .map_err(|_| RpcError::failed("Could not parse Google token refresh response."))?;
        let expires_in = parsed.expires_in.unwrap_or(3600).max(60);
        record.access_token = Some(parsed.access_token.clone());
        record.expires_at_ms = Some(now_ms() as i64 + expires_in * 1000);
        if let Some(rt) = parsed.refresh_token.filter(|s| !s.is_empty()) {
            record.refresh_token = Some(rt);
        }
        if record.email.is_none() {
            if let Some(email) = parsed.id_token.as_deref().and_then(email_from_id_token) {
                record.email = Some(email);
            }
        }
        self.save_google_record(&record).await?;
        Ok(parsed.access_token)
    }

    pub(crate) async fn google_request(
        &self,
        required_scope: GoogleScope,
        method: HttpMethod,
        url: &str,
        json_body: Option<&Value>,
        why: &str,
        sent: &str,
    ) -> Result<GoogleHttpResponse, RpcError> {
        let validated = self.validate_google_api_url(url)?;
        let record = self.load_google_record().await;
        if !record.is_connected() {
            return Err(RpcError::failed(format!("Connect your Google account before using {}.", required_scope.label())));
        }
        if !record.scopes.contains(&required_scope) {
            return Err(RpcError::failed(format!("Google account is missing {} permission. Reconnect with {} enabled.", required_scope.label(), required_scope.label())));
        }
        let now = now_ms() as i64;
        let token = match (&record.access_token, record.expires_at_ms) {
            (Some(t), Some(exp)) if !t.is_empty() && exp - now > REFRESH_SKEW_MS => t.clone(),
            (Some(t), None) if !t.is_empty() => t.clone(),
            _ => self.refresh_access_token(false).await?,
        };
        let body_str = json_body
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| RpcError::failed(format!("Could not encode request body: {e}")))?;

        self.note_first(validated.as_str(), why, sent).await?;
        let resp = {
            let (m, u, t, b) = (method.clone(), validated.to_string(), token, body_str.clone());
            blocking(move || send_bearer_request(m, u, t, b)).await?
        };
        if resp.status == 401 && record.refresh_token.as_deref().is_some_and(|s| !s.is_empty()) {
            let fresh = self.refresh_access_token(true).await?;
            self.note_first(validated.as_str(), why, sent).await?;
            let u = validated.to_string();
            return blocking(move || send_bearer_request(method, u, fresh, body_str)).await;
        }
        Ok(resp)
    }

    async fn exchange_authorization_code(
        &self,
        code: &str,
        redirect_uri: &str,
        code_verifier: &str,
        requested_scopes: &[GoogleScope],
    ) -> Result<(), String> {
        let mut record = self.load_google_record().await;
        let client_id = record.client_id.trim().to_string();
        if client_id.is_empty() {
            return Err("Google OAuth client ID is not configured.".into());
        }
        let token_url = self.google_token_url();
        self.note_first(&token_url, "Completed Google sign-in", "OAuth authorization code")
            .await
            .map_err(|e| e.message)?;
        let mut form = vec![
            ("grant_type".into(), "authorization_code".into()),
            ("code".into(), code.to_string()),
            ("redirect_uri".into(), redirect_uri.to_string()),
            ("client_id".into(), client_id),
            ("code_verifier".into(), code_verifier.to_string()),
        ];
        if let Some(secret) = record.client_secret.as_deref().filter(|s| !s.is_empty()) {
            form.push(("client_secret".into(), secret.to_string()));
        }
        let resp = blocking(move || send_form_post(token_url, form)).await.map_err(|e| e.message)?;
        if !(200..300).contains(&resp.status) {
            return Err(format!("Google token exchange failed (HTTP {}).", resp.status));
        }
        let parsed: TokenResponse = serde_json::from_str(&resp.body)
            .map_err(|_| "Could not parse Google token response.".to_string())?;
        let mut email = parsed.id_token.as_deref().and_then(email_from_id_token);
        if email.is_none() {
            let userinfo_url = self.google_userinfo_url();
            if self.note_first(&userinfo_url, "Read Google account email", "Google access token").await.is_ok() {
                let tok = parsed.access_token.clone();
                if let Ok(info_resp) = blocking(move || send_bearer_request(HttpMethod::GET, userinfo_url, tok, None)).await {
                    if (200..300).contains(&info_resp.status) {
                        if let Ok(v) = serde_json::from_str::<Value>(&info_resp.body) {
                            email = v.get("email").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
                        }
                    }
                }
            }
        }
        let now = now_ms() as i64;
        let expires_in = parsed.expires_in.unwrap_or(3600).max(60);
        record.access_token = Some(parsed.access_token);
        if let Some(rt) = parsed.refresh_token.filter(|s| !s.is_empty()) {
            record.refresh_token = Some(rt);
        }
        record.expires_at_ms = Some(now + expires_in * 1000);
        if email.is_some() {
            record.email = email;
        }
        record.scopes = requested_scopes.to_vec();
        record.connected_at = Some(now);
        self.save_google_record(&record).await.map_err(|e| e.message)?;
        Ok(())
    }

    pub(crate) async fn google_methods(self: &Arc<Self>, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "google.status" => Ok(serde_json::to_value(self.google_status().await).unwrap_or_default()),
            "google.setClient" => {
                let client_id = params
                    .get("clientId")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| RpcError::new(codes::INVALID_PARAMS, "clientId must be a non-empty string"))?
                    .to_string();
                let mut record = self.load_google_record().await;
                record.client_id = client_id;
                if let Some(secret_val) = params.get("clientSecret") {
                    record.client_secret = match secret_val {
                        Value::Null => None,
                        Value::String(s) if s.trim().is_empty() => None,
                        Value::String(s) => Some(s.trim().to_string()),
                        _ => return Err(RpcError::new(codes::INVALID_PARAMS, "clientSecret must be a string")),
                    };
                }
                self.save_google_record(&record).await?;
                let status = self.emit_google_changed().await;
                Ok(serde_json::to_value(status).unwrap_or_default())
            }
            "google.authStart" => {
                let record = self.load_google_record().await;
                let client_id = record.client_id.trim().to_string();
                if client_id.is_empty() {
                    return Err(RpcError::failed("Set a Google OAuth client ID first (google.setClient)."));
                }
                let scopes = parse_scopes(&params)?;
                let _ = self.cancel_pending_flow().await;
                *self.google.last_error.lock().await = None;

                let listener = TcpListener::bind("127.0.0.1:0")
                    .await
                    .map_err(|e| RpcError::failed(format!("Could not bind local OAuth callback port: {e}")))?;
                let port = listener
                    .local_addr()
                    .map_err(|e| RpcError::failed(format!("Could not read OAuth callback port: {e}")))?
                    .port();
                let redirect_uri = format!("http://127.0.0.1:{port}/callback");
                let state = random_base64url(32);
                let code_verifier = random_base64url(64);
                let code_challenge = pkce_challenge(&code_verifier);

                let mut auth_url = Url::parse(&self.google_auth_url())
                    .map_err(|_| RpcError::failed("Invalid Google OAuth authorization URL."))?;
                auth_url
                    .query_pairs_mut()
                    .append_pair("response_type", "code")
                    .append_pair("client_id", &client_id)
                    .append_pair("redirect_uri", &redirect_uri)
                    .append_pair("scope", &scope_string(&scopes))
                    .append_pair("state", &state)
                    .append_pair("code_challenge", &code_challenge)
                    .append_pair("code_challenge_method", "S256")
                    .append_pair("access_type", "offline")
                    .append_pair("prompt", "consent");

                let (cancel_tx, mut cancel_rx) = oneshot::channel();
                {
                    let mut flow = self.google.flow.lock().await;
                    *flow = AuthFlowState::AwaitingCallback { state: state.clone(), cancel_tx: Some(cancel_tx) };
                }
                self.emit_google_changed().await;

                let core = Arc::clone(self);
                let expected_state = state.clone();
                let timeout = self.google_auth_timeout();
                tokio::spawn(async move {
                    let deadline = tokio::time::sleep(timeout);
                    tokio::pin!(deadline);
                    loop {
                        tokio::select! {
                            _ = &mut cancel_rx => {
                                break;
                            }
                            _ = &mut deadline => {
                                if core.clear_flow_if_state(&expected_state).await {
                                    *core.google.last_error.lock().await = Some("Google sign-in timed out. Please try again.".into());
                                    core.emit_google_changed().await;
                                }
                                break;
                            }
                            accepted = listener.accept() => {
                                let Ok((mut stream, _)) = accepted else { continue };
                                let Some(target) = read_callback_target(&mut stream).await else {
                                    write_html(&mut stream, "400 Bad Request", "Invalid request", "Malformed OAuth callback request.").await;
                                    continue;
                                };
                                let Ok(parsed_url) = Url::parse(&format!("http://127.0.0.1{target}")) else {
                                    write_html(&mut stream, "400 Bad Request", "Invalid request", "Malformed OAuth callback URL.").await;
                                    continue;
                                };
                                if parsed_url.path() != "/callback" {
                                    write_html(&mut stream, "404 Not Found", "Not found", "Expected /callback.").await;
                                    continue;
                                }
                                let mut got_state: Option<String> = None;
                                let mut got_code: Option<String> = None;
                                let mut got_error: Option<String> = None;
                                for (k, v) in parsed_url.query_pairs() {
                                    match k.as_ref() {
                                        "state" => got_state = Some(v.into_owned()),
                                        "code" => got_code = Some(v.into_owned()),
                                        "error" => got_error = Some(v.into_owned()),
                                        _ => {}
                                    }
                                }
                                if !got_state.as_deref().is_some_and(|s| ct_eq(s, &expected_state)) {
                                    write_html(&mut stream, "400 Bad Request", "Sign-in rejected", "Invalid or mismatched OAuth state.").await;
                                    continue;
                                }
                                if let Some(err) = got_error {
                                    write_html(&mut stream, "200 OK", "Google sign-in cancelled", "You can close this tab and return to Local Transcribe.").await;
                                    if core.clear_flow_if_state(&expected_state).await {
                                        *core.google.last_error.lock().await = Some(format!("Google sign-in was not completed ({err})."));
                                        core.emit_google_changed().await;
                                    }
                                    break;
                                }
                                let Some(code) = got_code.filter(|c| !c.is_empty()) else {
                                    write_html(&mut stream, "400 Bad Request", "Missing code", "Authorization code was missing.").await;
                                    continue;
                                };
                                write_html(&mut stream, "200 OK", "Signed in to Google", "You can close this tab and return to Local Transcribe.").await;
                                let res = core.exchange_authorization_code(&code, &redirect_uri, &code_verifier, &scopes).await;
                                if core.clear_flow_if_state(&expected_state).await {
                                    *core.google.last_error.lock().await = res.err();
                                    core.emit_google_changed().await;
                                }
                                break;
                            }
                        }
                    }
                });

                Ok(json!({ "authUrl": auth_url.as_str(), "state": state }))
            }
            "google.authCancel" => {
                let cancelled = self.cancel_pending_flow().await;
                if cancelled {
                    self.emit_google_changed().await;
                }
                Ok(json!({ "cancelled": cancelled }))
            }
            "google.disconnect" => {
                let revoke = params.get("revoke").and_then(Value::as_bool).unwrap_or(true);
                let _ = self.cancel_pending_flow().await;
                let mut record = self.load_google_record().await;
                if revoke {
                    let token_to_revoke = record
                        .refresh_token
                        .clone()
                        .filter(|s| !s.is_empty())
                        .or_else(|| record.access_token.clone().filter(|s| !s.is_empty()));
                    if let Some(tok) = token_to_revoke {
                        let revoke_url = self.google_revoke_url();
                        if self.note_first(&revoke_url, "Revoked Google account access", "OAuth token").await.is_ok() {
                            let _ = blocking(move || send_form_post(revoke_url, vec![("token".into(), tok)])).await;
                        }
                    }
                }
                record.access_token = None;
                record.refresh_token = None;
                record.expires_at_ms = None;
                record.email = None;
                record.scopes.clear();
                record.connected_at = None;
                self.save_google_record(&record).await?;
                *self.google.last_error.lock().await = None;
                let status = self.emit_google_changed().await;
                Ok(serde_json::to_value(status).unwrap_or_default())
            }
            _ => Err(RpcError::new(codes::METHOD_NOT_FOUND, format!("Unknown method: {method}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{all_hosts, CoreConfig};
    use std::io::{Read, Write};
    use std::net::TcpListener as StdTcpListener;

    fn test_core(root: &std::path::Path) -> Arc<Core> {
        Core::open(CoreConfig {
            data_dir: root.join("data"),
            models_dir: None,
            whisper_cli: None,
            diarize_dir: None,
            mirror_dir: Some(root.join("mirror")),
            calendar_allowed_hosts: all_hosts(),
        })
        .unwrap()
    }

    fn fake_id_token(email: &str) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = URL_SAFE_NO_PAD.encode(json!({ "email": email }).to_string().as_bytes());
        format!("{header}.{payload}.sig")
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            let s = String::from_utf8_lossy(&buf);
            if let Some(idx) = s.find("\r\n\r\n") {
                let len: usize = s[..idx]
                    .lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
                    .unwrap_or(0);
                if buf.len() >= idx + 4 + len {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn pkce_s256_matches_rfc7636_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(pkce_challenge(verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[tokio::test]
    async fn oauth_loopback_rejects_bad_state_exchanges_code_and_refreshes_token() {
        let mock = StdTcpListener::bind("127.0.0.1:0").unwrap();
        let mock_port = mock.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{mock_port}");

        let server = std::thread::spawn(move || {
            let mut captured = Vec::new();
            // 1) Token exchange
            let (mut s, _) = mock.accept().unwrap();
            let req = read_http_request(&mut s);
            captured.push(req);
            let body = json!({
                "access_token": "tok-1",
                "refresh_token": "ref-1",
                "expires_in": 3600,
                "id_token": fake_id_token("alice@example.com")
            })
            .to_string();
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).unwrap();

            // 2) First API call returns 401 -> triggers refresh
            let (mut s, _) = mock.accept().unwrap();
            let req = read_http_request(&mut s);
            captured.push(req);
            write!(s, "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n").unwrap();

            // 3) Token refresh
            let (mut s, _) = mock.accept().unwrap();
            let req = read_http_request(&mut s);
            captured.push(req);
            let body = json!({ "access_token": "tok-2", "expires_in": 3600 }).to_string();
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).unwrap();

            // 4) Retried API call succeeds
            let (mut s, _) = mock.accept().unwrap();
            let req = read_http_request(&mut s);
            captured.push(req);
            let body = r#"{"summary":"Work"}"#;
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).unwrap();

            captured
        });

        let root = tempfile::tempdir().unwrap();
        let core = test_core(root.path());
        core.set_google_test_endpoints(TestGoogleEndpoints {
            auth_url: format!("{base}/auth"),
            token_url: format!("{base}/token"),
            revoke_url: format!("{base}/revoke"),
            userinfo_url: format!("{base}/userinfo"),
            calendar_api_base: format!("{base}/calendar/v3"),
            gmail_api_base: format!("{base}/gmail/v1"),
            timeout: Duration::from_secs(10),
        });

        let mut events = core.subscribe();
        let (st, _) = core
            .call("google.setClient", json!({ "clientId": "cid-123", "clientSecret": "csec-999" }), None)
            .await
            .unwrap();
        assert_eq!(st["hasClientId"], true);
        assert_eq!(st["clientId"], "cid-123");
        assert_eq!(st["hasClientSecret"], true);
        assert!(st.get("clientSecret").is_none());

        let (start, _) = core.call("google.authStart", json!({ "scopes": ["calendar"] }), None).await.unwrap();
        let auth_url = Url::parse(start["authUrl"].as_str().unwrap()).unwrap();
        let state = start["state"].as_str().unwrap().to_string();
        let redirect_uri = auth_url
            .query_pairs()
            .find_map(|(k, v)| (k == "redirect_uri").then(|| v.into_owned()))
            .unwrap();
        let challenge = auth_url
            .query_pairs()
            .find_map(|(k, v)| (k == "code_challenge").then(|| v.into_owned()))
            .unwrap();
        assert!(!challenge.is_empty());

        let bad_resp = blocking({
            let u = format!("{redirect_uri}?state=wrong&code=abc");
            move || {
                let r = Client::builder().redirect(Policy::none()).build().unwrap().get(&u).send().unwrap();
                Ok((r.status().as_u16(), r.headers().get("cache-control").unwrap().to_str().unwrap().to_string()))
            }
        })
        .await
        .unwrap();
        assert_eq!(bad_resp.0, 400);
        assert_eq!(bad_resp.1, "no-store");

        let (still_pending, _) = core.call("google.status", json!({}), None).await.unwrap();
        assert_eq!(still_pending["pending"], true);
        assert_eq!(still_pending["connected"], false);

        let ok_resp = blocking({
            let u = format!("{redirect_uri}?state={state}&code=auth-code-42");
            move || {
                let r = Client::builder().redirect(Policy::none()).build().unwrap().get(&u).send().unwrap();
                Ok((
                    r.status().as_u16(),
                    r.headers().get("content-security-policy").unwrap().to_str().unwrap().to_string(),
                ))
            }
        })
        .await
        .unwrap();
        assert_eq!(ok_resp.0, 200);
        assert_eq!(ok_resp.1, "default-src 'none'");

        // Wait for google.changed with connected == true
        let connected_event = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let ev = events.recv().await.unwrap();
                if ev["type"] == "google.changed" && ev["connected"] == true {
                    return ev;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(connected_event["email"], "alice@example.com");
        assert_eq!(connected_event["scopes"], json!(["calendar"]));
        assert_eq!(connected_event["pending"], false);
        assert!(connected_event.get("accessToken").is_none());
        assert!(connected_event.get("refreshToken").is_none());

        // google-auth must be redacted from settings.get and rejected in settings.set
        let (all_settings, _) = core.call("settings.get", json!({}), None).await.unwrap();
        assert!(all_settings.get(GOOGLE_AUTH_KEY).is_none());
        let (one_setting, _) = core.call("settings.get", json!({ "key": GOOGLE_AUTH_KEY }), None).await.unwrap();
        assert!(one_setting.is_null());
        let (with_state, _) = core.call("settings.get", json!({ "withState": true }), None).await.unwrap();
        assert!(with_state["values"].get(GOOGLE_AUTH_KEY).is_none());
        assert!(core.call("settings.set", json!({ "key": GOOGLE_AUTH_KEY, "value": {} }), None).await.is_err());

        // Trigger 401 -> refresh -> retry
        let resp = core
            .google_request(
                GoogleScope::Calendar,
                HttpMethod::GET,
                &format!("{base}/calendar/v3/calendars/primary"),
                None,
                "Test",
                "Test",
            )
            .await
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, r#"{"summary":"Work"}"#);

        let captured = server.join().unwrap();
        assert_eq!(captured.len(), 4);
        assert!(captured[0].contains("code=auth-code-42") && captured[0].contains("code_verifier=") && captured[0].contains("client_secret=csec-999"));
        assert!(captured[1].contains("authorization: Bearer tok-1") || captured[1].contains("Authorization: Bearer tok-1"));
        assert!(captured[2].contains("grant_type=refresh_token") && captured[2].contains("refresh_token=ref-1"));
        assert!(captured[3].contains("authorization: Bearer tok-2") || captured[3].contains("Authorization: Bearer tok-2"));
    }

    #[tokio::test]
    async fn auth_cancel_and_disconnect_clear_state_and_keep_client() {
        let root = tempfile::tempdir().unwrap();
        let core = test_core(root.path());

        core.call("google.setClient", json!({ "clientId": "cid-abc" }), None).await.unwrap();
        let (cancelled_idle, _) = core.call("google.authCancel", json!({}), None).await.unwrap();
        assert_eq!(cancelled_idle["cancelled"], false);

        core.call("google.authStart", json!({}), None).await.unwrap();
        let (pending, _) = core.call("google.status", json!({}), None).await.unwrap();
        assert_eq!(pending["pending"], true);

        let (cancelled, _) = core.call("google.authCancel", json!({}), None).await.unwrap();
        assert_eq!(cancelled["cancelled"], true);
        let (after_cancel, _) = core.call("google.status", json!({}), None).await.unwrap();
        assert_eq!(after_cancel["pending"], false);

        let auth = GoogleAuthRecord {
            client_id: "cid-abc".into(),
            access_token: Some("tok".into()),
            refresh_token: Some("ref".into()),
            expires_at_ms: Some(now_ms() as i64 + 60_000),
            email: Some("bob@example.com".into()),
            scopes: vec![GoogleScope::Calendar, GoogleScope::Gmail],
            connected_at: Some(now_ms() as i64),
            ..Default::default()
        };
        crate::settings::set(core.data_dir(), &core.engine.config.secret_key, GOOGLE_AUTH_KEY, serde_json::to_value(auth).unwrap()).unwrap();

        let (disconnected, _) = core.call("google.disconnect", json!({ "revoke": false }), None).await.unwrap();
        assert_eq!(disconnected["connected"], false);
        assert_eq!(disconnected["hasClientId"], true);
        assert_eq!(disconnected["clientId"], "cid-abc");
        assert!(disconnected["email"].is_null());
        assert_eq!(disconnected["scopes"], json!([]));
    }
}
