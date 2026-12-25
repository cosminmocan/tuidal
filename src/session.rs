//! session.rs — Tidal login, token refresh and authenticated requests.
//!
//! The session file is re-read before every request, so a login or refresh done by another
//! tuidal is picked up. It keeps tidalapi's format, so existing logins carry over.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use tokio::process::Command;

/// Refresh this long before expiry.
const REFRESH_MARGIN: chrono::Duration = chrono::Duration::minutes(5);
const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(60);
const ABUSE_BACKOFF: Duration = Duration::from_secs(30 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const SCOPE: &str = "r_usr w_usr w_sub";
/// Where Tidal sends the browser after a login. It is meant for the Android app, so a
/// desktop browser shows "page not found", but its address holds the login code.
const REDIRECT_URI: &str = "https://tidal.com/android/login/auth";

// The client headers tidalapi sends.
const USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 12; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/91.0.4472.114 Safari/537.36";
const CLIENT_VERSION: &str = "2025.7.16";

/// Prints tidalapi's OAuth client. Tidal has no public one, so it is not part of this repository.
const CLIENT_SCRIPT: &str = "\
import json, tidalapi
c = tidalapi.Config()
print(json.dumps({'device': [c.client_id, c.client_secret], 'pkce': [c.client_id_pkce, c.client_secret_pkce]}))";

#[derive(Debug, Clone, PartialEq)]
pub enum TidalError {
    /// No usable session: the user has to log in.
    LoginRequired,
    /// The pasted text is not the address of the page Tidal shows after a login.
    BadLoginAddress,
    /// The access token expired; `request` handles this by refreshing once.
    TokenExpired,
    /// Tidal asked us to slow down, so nothing is sent for this many seconds.
    BackingOff(u64),
    Api { status: u16, message: String },
    Network(String),
    Other(String),
}

impl fmt::Display for TidalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LoginRequired => write!(f, "not logged in to Tidal"),
            Self::BadLoginAddress => write!(f, "that address has no login code"),
            Self::TokenExpired => write!(f, "Tidal session expired"),
            Self::BackingOff(secs) => write!(f, "Tidal is limiting requests, retry in {secs}s"),
            Self::Api { status, message } => write!(f, "Tidal error {status}: {message}"),
            Self::Network(e) => write!(f, "network error: {e}"),
            Self::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for TidalError {}

impl From<reqwest::Error> for TidalError {
    fn from(e: reqwest::Error) -> Self {
        // Request URLs can carry the session id; keep them out of messages.
        Self::Network(e.without_url().to_string())
    }
}

type Result<T> = std::result::Result<T, TidalError>;

/// A device login waiting for the user to approve it in the browser.
#[derive(Debug, Clone)]
pub struct DeviceLogin {
    pub device_code: String,
    pub user_code: String,
    pub url: String,
    interval: Duration,
    expires_in: Duration,
}

/// A browser (PKCE) login waiting for the user to paste the address they end up on.
#[derive(Debug, Clone)]
pub struct BrowserLogin {
    pub url: String,
    verifier: String,
    unique_key: String,
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    File::open("/dev/urandom")
        .and_then(|mut source| source.read_exact(&mut bytes))
        .map_err(|e| TidalError::Other(format!("no random numbers available: {e}")))?;
    Ok(bytes)
}

fn login_code(pasted: &str) -> Result<String> {
    reqwest::Url::parse(pasted.trim())
        .ok()
        .and_then(|url| url.query_pairs().find(|(key, _)| key == "code").map(|(_, code)| code.into_owned()))
        .filter(|code| !code.is_empty())
        .ok_or(TidalError::BadLoginAddress)
}

#[derive(Debug, Clone)]
struct Endpoints {
    api: String,
    auth: String,
}

/// tidalapi's session file: every field is wrapped as `{"data": ...}`.
#[derive(Clone)]
struct Stored(Value);

impl Stored {
    fn text(&self, key: &str) -> &str {
        self.0[key]["data"].as_str().unwrap_or_default()
    }
    fn set(&mut self, key: &str, value: Value) {
        self.0[key] = json!({ "data": value });
    }
    fn access_token(&self) -> &str {
        self.text("access_token")
    }
    /// An unknown expiry counts as valid; Tidal's expired-token answer covers that case.
    fn expires_within(&self, margin: chrono::Duration) -> bool {
        DateTime::parse_from_rfc3339(self.text("expiry_time"))
            .is_ok_and(|expiry| expiry.with_timezone(&Utc) - Utc::now() <= margin)
    }
    /// Applies a token endpoint response. Tidal may rotate the refresh token, which
    /// invalidates the previous one; when it is absent the current one stays valid.
    fn apply_token(&mut self, token: &Value) -> Result<()> {
        let access = token["access_token"]
            .as_str()
            .ok_or_else(|| TidalError::Other("Tidal sent no access token".into()))?;
        self.set("access_token", access.into());
        self.set("token_type", token["token_type"].as_str().unwrap_or("Bearer").into());
        if let Some(refresh) = token["refresh_token"].as_str() {
            self.set("refresh_token", refresh.into());
        }
        let expiry = token["expires_in"]
            .as_i64()
            .map(|secs| (Utc::now() + chrono::Duration::seconds(secs)).to_rfc3339());
        self.set("expiry_time", expiry.into());
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Account {
    access_token: String,
    user_id: u64,
    session_id: String,
    country_code: String,
}

pub struct Session {
    http: reqwest::Client,
    endpoints: Endpoints,
    file: PathBuf,
    python_path: String,
    refresh_lock: tokio::sync::Mutex<()>,
    account: Mutex<Option<Account>>,
    backoff_until: Mutex<Option<Instant>>,
}

impl Session {
    pub fn new() -> Self {
        let python_path = std::env::var("TUIDAL_PYTHON_PATH").unwrap_or_else(|_| "python3".into());
        // Existing sessions live in ~/.config on every platform, so this can't be dirs::config_dir().
        let file = dirs::home_dir()
            .unwrap_or_default()
            .join(".config/tidal-tui/tidalapi_session.json");
        let endpoints = Endpoints {
            api: "https://api.tidal.com/v1".into(),
            auth: "https://auth.tidal.com/v1/oauth2".into(),
        };
        Self::with(python_path, file, endpoints)
    }

    fn with(python_path: String, file: PathBuf, endpoints: Endpoints) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .expect("HTTP client");
        Self {
            http,
            endpoints,
            file,
            python_path,
            refresh_lock: tokio::sync::Mutex::new(()),
            account: Mutex::new(None),
            backoff_until: Mutex::new(None),
        }
    }

    // ── Requests ──────────────────────────────────────────────────────────────

    /// Succeeds if Tidal accepts the saved session.
    pub async fn check(self: &Arc<Self>) -> Result<()> {
        self.account().await.map(|_| ())
    }

    pub async fn user_id(self: &Arc<Self>) -> Result<u64> {
        self.account().await.map(|account| account.user_id)
    }

    /// GET an API path as the logged-in user.
    pub async fn get(self: &Arc<Self>, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let account = self.account().await?;
        let mut full = vec![
            ("sessionId", account.session_id.as_str()),
            ("countryCode", account.country_code.as_str()),
        ];
        full.extend_from_slice(query);
        self.request(path, &full).await
    }

    /// Tidal wants the account's country on every call. Looked up once per access token.
    async fn account(self: &Arc<Self>) -> Result<Account> {
        let token = self.fresh_session().await?.access_token().to_string();
        if let Some(account) = self.account.lock().unwrap().as_ref()
            && account.access_token == token
        {
            return Ok(account.clone());
        }
        let info = self.request("sessions", &[]).await?;
        let account = Account {
            // `request` may have refreshed, so key on what is stored now.
            access_token: self.read()?.access_token().to_string(),
            user_id: info["userId"].as_u64().unwrap_or_default(),
            session_id: info["sessionId"].as_str().unwrap_or_default().to_string(),
            country_code: info["countryCode"]
                .as_str()
                .ok_or_else(|| TidalError::Other("Tidal sent no country code".into()))?
                .to_string(),
        };
        *self.account.lock().unwrap() = Some(account.clone());
        Ok(account)
    }

    async fn request(self: &Arc<Self>, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        let stored = self.fresh_session().await?;
        match self.send(&stored, path, query).await {
            Err(TidalError::TokenExpired) => {
                // Retry exactly once; a second expiry (e.g. clock skew) is a real error.
                let stored = self.refresh(stored.access_token()).await?;
                self.send(&stored, path, query).await
            }
            result => result,
        }
    }

    async fn send(&self, stored: &Stored, path: &str, query: &[(&str, &str)]) -> Result<Value> {
        self.check_backoff()?;
        let response = self
            .http
            .get(format!("{}/{path}", self.endpoints.api))
            .bearer_auth(stored.access_token())
            .header("x-tidal-client-version", CLIENT_VERSION)
            .query(query)
            .send()
            .await?;
        self.parse(response).await
    }

    async fn parse(&self, response: reqwest::Response) -> Result<Value> {
        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok())
            .filter(|secs| *secs > 0)
            .map(Duration::from_secs);
        let text = response.text().await?;

        if status.is_success() {
            return serde_json::from_str(&text)
                .map_err(|e| TidalError::Other(format!("unexpected answer from Tidal: {e}")));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(self.back_off(retry_after.unwrap_or(RATE_LIMIT_BACKOFF), "rate limited"));
        }
        let lower = text.to_lowercase();
        if status == StatusCode::FORBIDDEN && (lower.contains("abuse") || lower.contains("suspend")) {
            return Err(self.back_off(retry_after.unwrap_or(ABUSE_BACKOFF), "abuse response"));
        }

        let body: Value = serde_json::from_str(&text).unwrap_or_default();
        let message = body["userMessage"].as_str().unwrap_or_default();
        // Other 401s exist, e.g. 4005 "Asset is not ready for playback"; refreshing won't help those.
        if status == StatusCode::UNAUTHORIZED
            && (body["subStatus"] == 11003 || message.starts_with("The token has expired"))
        {
            return Err(TidalError::TokenExpired);
        }
        let message = if message.is_empty() {
            status.canonical_reason().unwrap_or("unknown error")
        } else {
            message
        };
        Err(TidalError::Api { status: status.as_u16(), message: message.to_string() })
    }

    // ── Backoff ───────────────────────────────────────────────────────────────

    fn back_off(&self, wait: Duration, reason: &str) -> TidalError {
        crate::log::log_debug("session", &format!("{reason}: pausing requests for {}s", wait.as_secs()));
        let until = Instant::now() + wait;
        let mut current = self.backoff_until.lock().unwrap();
        // Never shorten a pause that is already running.
        *current = Some(current.map_or(until, |c| c.max(until)));
        TidalError::BackingOff(wait.as_secs())
    }

    fn check_backoff(&self) -> Result<()> {
        match *self.backoff_until.lock().unwrap() {
            Some(until) if until > Instant::now() => {
                Err(TidalError::BackingOff((until - Instant::now()).as_secs() + 1))
            }
            _ => Ok(()),
        }
    }

    // ── Token refresh ─────────────────────────────────────────────────────────

    async fn fresh_session(self: &Arc<Self>) -> Result<Stored> {
        self.check_backoff()?;
        let stored = self.read()?;
        if !stored.expires_within(REFRESH_MARGIN) {
            return Ok(stored);
        }
        match self.refresh(stored.access_token()).await {
            // The old token still has a few minutes left, so a failed early refresh isn't fatal.
            Err(e) if !stored.expires_within(chrono::Duration::zero()) => {
                crate::log::log_debug("session", &format!("early token refresh failed: {e}"));
                Ok(stored)
            }
            result => result,
        }
    }

    /// Replaces `stale` with a new access token, at most once for concurrent callers.
    async fn refresh(self: &Arc<Self>, stale: &str) -> Result<Stored> {
        let session = Arc::clone(self);
        let stale = stale.to_string();
        // Own task: once Tidal has rotated the refresh token the new one must reach the disk,
        // even if the caller goes away (e.g. an HTTP API client that disconnects).
        tokio::spawn(async move { session.refresh_locked(&stale).await })
            .await
            .map_err(|e| TidalError::Other(format!("token refresh failed: {e}")))?
    }

    async fn refresh_locked(&self, stale: &str) -> Result<Stored> {
        let _guard = self.refresh_lock.lock().await;
        let _file_guard = self.lock_file().await;

        // Someone else may have refreshed while we waited for the locks.
        let mut stored = self.read()?;
        if stored.access_token() != stale {
            return Ok(stored);
        }
        let refresh_token = stored.text("refresh_token").to_string();
        if refresh_token.is_empty() {
            return Err(TidalError::LoginRequired);
        }

        let pkce = stored.0["is_pkce"]["data"].as_bool().unwrap_or(false);
        let (id, secret) = self.oauth_client(pkce, false).await?;
        let (status, body) = self
            .post_auth("token", &[
                ("grant_type", "refresh_token"),
                ("refresh_token", &refresh_token),
                ("client_id", &id),
                ("client_secret", &secret),
            ])
            .await?;
        if !status.is_success() {
            let error = body["error"].as_str().unwrap_or("unknown error");
            crate::log::log_debug("session", &format!("token refresh rejected: {status} {error}"));
            return Err(match error {
                "invalid_grant" => TidalError::LoginRequired,
                _ => TidalError::Api { status: status.as_u16(), message: error.to_string() },
            });
        }
        stored.apply_token(&body)?;
        self.write(&stored)?;
        crate::log::log_debug("session", "access token refreshed");
        Ok(stored)
    }

    /// Keeps a second tuidal instance from spending the same refresh token.
    async fn lock_file(&self) -> Option<File> {
        let path = self.file.with_extension("lock");
        tokio::task::spawn_blocking(move || {
            let file = OpenOptions::new().create(true).append(true).mode(0o600).open(path).ok()?;
            file.lock().ok()?;
            Some(file)
        })
        .await
        .ok()?
    }

    // ── Device login ──────────────────────────────────────────────────────────

    pub async fn start_login(&self) -> Result<DeviceLogin> {
        let (id, _) = self.oauth_client(false, true).await?;
        let (status, body) = self
            .post_auth("device_authorization", &[("client_id", &id), ("scope", SCOPE)])
            .await?;
        let field = |key: &str| body[key].as_str().map(str::to_string);
        match (field("deviceCode"), field("userCode")) {
            (Some(device_code), Some(user_code)) if status.is_success() => Ok(DeviceLogin {
                device_code,
                user_code,
                url: field("verificationUriComplete")
                    .or_else(|| field("verificationUri"))
                    .unwrap_or_else(|| "link.tidal.com".into()),
                interval: Duration::from_secs(body["interval"].as_u64().unwrap_or(2).max(1)),
                expires_in: Duration::from_secs(body["expiresIn"].as_u64().unwrap_or(300)),
            }),
            _ => Err(TidalError::Api {
                status: status.as_u16(),
                message: "could not start the login".into(),
            }),
        }
    }

    /// Waits for the user to approve the login, then saves the session.
    pub async fn finish_login(&self, login: &DeviceLogin) -> Result<()> {
        let (id, secret) = self.oauth_client(false, false).await?;
        let deadline = Instant::now() + login.expires_in;
        let mut interval = login.interval;

        while Instant::now() < deadline {
            tokio::time::sleep(interval).await;
            let answer = self
                .post_auth("token", &[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("device_code", &login.device_code),
                    ("client_id", &id),
                    ("client_secret", &secret),
                    ("scope", SCOPE),
                ])
                .await;
            let (status, body) = match answer {
                Ok(answer) => answer,
                // A dropped connection shouldn't cost the user their login.
                Err(TidalError::Network(_)) => continue,
                Err(e) => return Err(e),
            };
            if status.is_success() {
                return self.save_login(&body, false).await;
            }
            match body["error"].as_str().unwrap_or_default() {
                "authorization_pending" => {}
                "slow_down" => interval += Duration::from_secs(5),
                "expired_token" => break,
                _ if status.is_server_error() => {}
                error => {
                    return Err(TidalError::Api {
                        status: status.as_u16(),
                        message: format!("login rejected ({error})"),
                    });
                }
            }
        }
        Err(TidalError::Other("the login code expired, try again".into()))
    }

    // ── Browser login ─────────────────────────────────────────────────────────

    /// Tidal only serves lossless audio to sessions created this way.
    pub async fn start_browser_login(&self) -> Result<BrowserLogin> {
        let (id, _) = self.oauth_client(true, true).await?;
        let verifier = URL_SAFE_NO_PAD.encode(random_bytes::<32>()?);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
        let unique_key = format!("{:016x}", u64::from_ne_bytes(random_bytes()?));
        let url = reqwest::Url::parse_with_params("https://login.tidal.com/authorize", [
            ("response_type", "code"),
            ("redirect_uri", REDIRECT_URI),
            ("client_id", &id),
            ("lang", "EN"),
            ("appMode", "android"),
            ("client_unique_key", &unique_key),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("restrict_signup", "true"),
        ])
        .map_err(|e| TidalError::Other(format!("could not build the login address: {e}")))?;
        Ok(BrowserLogin { url: url.into(), verifier, unique_key })
    }

    /// Trades the code in the pasted address for a session. The code works only once.
    pub async fn finish_browser_login(&self, login: &BrowserLogin, pasted: &str) -> Result<()> {
        let code = login_code(pasted)?;
        let (id, _) = self.oauth_client(true, false).await?;
        let (status, body) = self
            .post_auth("token", &[
                ("grant_type", "authorization_code"),
                ("code", &code),
                ("client_id", &id),
                ("redirect_uri", REDIRECT_URI),
                // Literal plus signs here, unlike the device login: this is what tidalapi sends.
                ("scope", "r_usr+w_usr+w_sub"),
                ("code_verifier", &login.verifier),
                ("client_unique_key", &login.unique_key),
            ])
            .await?;
        if !status.is_success() {
            let error = body["error"].as_str().unwrap_or("unknown error");
            return Err(TidalError::Api {
                status: status.as_u16(),
                message: format!("login rejected ({error})"),
            });
        }
        self.save_login(&body, true).await
    }

    /// Replaces the saved session. Takes the refresh locks, so that a refresh of the old
    /// session that is still running can't overwrite the new one.
    async fn save_login(&self, token: &Value, pkce: bool) -> Result<()> {
        let _guard = self.refresh_lock.lock().await;
        let _file_guard = self.lock_file().await;
        let mut stored = Stored(json!({}));
        stored.set("session_id", Value::Null);
        stored.set("is_pkce", pkce.into());
        stored.set("refresh_token", Value::Null);
        stored.apply_token(token)?;
        self.write(&stored)
    }

    /// POST to the OAuth server. Error answers carry data the caller needs, so any status is Ok.
    async fn post_auth(&self, path: &str, form: &[(&str, &str)]) -> Result<(StatusCode, Value)> {
        let response = self
            .http
            .post(format!("{}/{path}", self.endpoints.auth))
            .form(form)
            .send()
            .await?;
        let status = response.status();
        let text = response.text().await?;
        Ok((status, serde_json::from_str(&text).unwrap_or_default()))
    }

    /// Tidal's OAuth client. Read from tidalapi once and remembered, so Python is only needed
    /// for the first login. Logins ask tidalapi again, in case an update brought a new client.
    async fn oauth_client(&self, pkce: bool, login: bool) -> Result<(String, String)> {
        let pick = |clients: &Value| {
            let client = &clients[if pkce { "pkce" } else { "device" }];
            Some((client[0].as_str()?.to_string(), client[1].as_str()?.to_string()))
        };
        let file = self.file.with_file_name("oauth_client.json");
        let saved = fs::read(&file).ok()
            .and_then(|text| serde_json::from_slice(&text).ok())
            .and_then(|clients| pick(&clients));
        if let (Some(client), false) = (&saved, login) {
            return Ok(client.clone());
        }
        match self.tidalapi_clients().await {
            Ok(clients) if pick(&clients).is_some() => {
                if let Err(e) = write_private(&file, &clients.to_string()) {
                    crate::log::log_debug("session", &format!("could not save the OAuth client: {e}"));
                }
                Ok(pick(&clients).unwrap())
            }
            result => saved.ok_or_else(|| result.err().unwrap_or_else(|| {
                TidalError::Other(format!("tidalapi is not usable from {}", self.python_path))
            })),
        }
    }

    async fn tidalapi_clients(&self) -> Result<Value> {
        let output = Command::new(&self.python_path)
            .args(["-c", CLIENT_SCRIPT])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| TidalError::Other(format!("could not run {}: {e}", self.python_path)))?;
        if !output.status.success() {
            crate::log::log_debug("session", String::from_utf8_lossy(&output.stderr).trim());
        }
        Ok(serde_json::from_slice(&output.stdout).unwrap_or_default())
    }

    // ── Session file ──────────────────────────────────────────────────────────

    fn read(&self) -> Result<Stored> {
        let text = fs::read_to_string(&self.file).map_err(|_| TidalError::LoginRequired)?;
        let stored = Stored(serde_json::from_str(&text).map_err(|_| TidalError::LoginRequired)?);
        if stored.access_token().is_empty() {
            return Err(TidalError::LoginRequired);
        }
        Ok(stored)
    }

    fn write(&self, stored: &Stored) -> Result<()> {
        write_private(&self.file, &stored.0.to_string())
            .map_err(|e| TidalError::Other(format!("could not save the Tidal session: {e}")))
    }
}

/// Writes to a private temp file and renames it, so nobody reads half a file.
pub(crate) fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::{
        extract::{Form, Request, State},
        response::{IntoResponse, Response},
        Json, Router,
    };
    use std::collections::{HashMap, VecDeque};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};

    type Reply = (u16, Value);

    /// Stand-in for Tidal: scripted token answers, API answers by path, and a request log.
    #[derive(Default)]
    pub(crate) struct Mock {
        pub token_replies: Mutex<VecDeque<Reply>>,
        pub token_forms: Mutex<Vec<HashMap<String, String>>>,
        pub api_replies: Mutex<HashMap<String, VecDeque<Reply>>>,
        pub api_calls: Mutex<Vec<(String, String)>>,
        pub api_queries: Mutex<Vec<(String, String)>>,
    }

    impl Mock {
        pub fn on(&self, path: &str, status: u16, body: Value) {
            self.api_replies.lock().unwrap().entry(path.into()).or_default().push_back((status, body));
        }
        pub fn queries(&self, path: &str) -> Vec<String> {
            self.api_queries.lock().unwrap().iter().filter(|(p, _)| p == path).map(|(_, q)| q.clone()).collect()
        }
        pub fn paths(&self) -> Vec<String> {
            self.api_calls.lock().unwrap().iter().map(|(path, _)| path.clone()).collect()
        }
    }

    fn reply((status, body): Reply) -> Response {
        (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
    }

    async fn token(State(mock): State<Arc<Mock>>, Form(form): Form<HashMap<String, String>>) -> Response {
        mock.token_forms.lock().unwrap().push(form);
        // Long enough for concurrent callers to pile up on the refresh lock.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let next = mock.token_replies.lock().unwrap().pop_front();
        reply(next.unwrap_or((400, json!({"error": "invalid_grant"}))))
    }

    async fn api(State(mock): State<Arc<Mock>>, req: Request) -> Response {
        let path = req.uri().path().trim_start_matches("/v1/").to_string();
        let auth = req.headers()["authorization"].to_str().unwrap().to_string();
        mock.api_calls.lock().unwrap().push((path.clone(), auth));
        mock.api_queries.lock().unwrap().push((path.clone(), req.uri().query().unwrap_or_default().to_string()));
        if path == "sessions" {
            return reply((200, json!({"sessionId": "sid", "countryCode": "RO", "userId": 1})));
        }
        let next = mock.api_replies.lock().unwrap().get_mut(&path).and_then(VecDeque::pop_front);
        reply(next.unwrap_or((404, json!({"userMessage": "not found"}))))
    }

    /// Temp session file, removed when the test ends.
    pub(crate) struct Dir(pub PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) async fn mock_session(expires_in_secs: Option<i64>) -> (Arc<Session>, Arc<Mock>, Dir) {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = Dir(std::env::temp_dir().join(format!("tuidal-test-{}-{n}", std::process::id())));
        fs::create_dir_all(&dir.0).unwrap();

        let mock = Arc::new(Mock::default());
        let router = Router::new()
            .route("/auth/token", axum::routing::post(token))
            .route("/auth/device_authorization", axum::routing::post(|| async {
                Json(json!({"deviceCode": "dev", "userCode": "ABCDE", "verificationUri": "link.tidal.com",
                            "verificationUriComplete": "link.tidal.com/ABCDE", "expiresIn": 30, "interval": 1}))
            }))
            .fallback(api)
            .with_state(mock.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let endpoints = Endpoints { api: format!("{base}/v1"), auth: format!("{base}/auth") };
        let python = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_python.sh").to_string();
        let session = Session::with(python, dir.0.join("tidalapi_session.json"), endpoints);
        if let Some(secs) = expires_in_secs {
            // Exactly what tidalapi writes, including Python's isoformat() timestamps.
            let expiry = (Utc::now() + chrono::Duration::seconds(secs)).format("%Y-%m-%dT%H:%M:%S%.6f+00:00");
            fs::write(&session.file, json!({
                "token_type": {"data": "Bearer"}, "session_id": {"data": "old-sid"},
                "access_token": {"data": "access-1"}, "refresh_token": {"data": "refresh-1"},
                "is_pkce": {"data": false}, "expiry_time": {"data": expiry.to_string()},
            }).to_string()).unwrap();
        }
        (Arc::new(session), mock, dir)
    }

    fn new_token(n: u32) -> Reply {
        (200, json!({"access_token": format!("access-{n}"), "refresh_token": format!("refresh-{n}"),
                     "token_type": "Bearer", "expires_in": 14400}))
    }

    #[tokio::test]
    async fn valid_token_is_used_without_refresh_and_account_is_cached() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        mock.on("tracks/1", 200, json!({"id": 1}));
        mock.on("tracks/1", 200, json!({"id": 1}));
        session.get("tracks/1", &[]).await.unwrap();
        session.get("tracks/1", &[]).await.unwrap();
        assert_eq!(mock.paths(), ["sessions", "tracks/1", "tracks/1"]);
        assert!(mock.token_forms.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn concurrent_callers_refresh_once_and_save_the_rotated_token() {
        let (session, mock, _dir) = mock_session(Some(10)).await;
        mock.token_replies.lock().unwrap().push_back(new_token(2));
        let calls: Vec<_> = (0..8)
            .map(|_| {
                let session = session.clone();
                tokio::spawn(async move { session.fresh_session().await })
            })
            .collect();
        for call in calls {
            call.await.unwrap().unwrap();
        }

        let forms = mock.token_forms.lock().unwrap().clone();
        assert_eq!(forms.len(), 1);
        assert_eq!(forms[0]["refresh_token"], "refresh-1");
        assert_eq!(forms[0]["client_id"], "device-id");
        let stored = session.read().unwrap();
        assert_eq!(stored.access_token(), "access-2");
        assert_eq!(stored.text("refresh_token"), "refresh-2");
        assert_eq!(stored.text("session_id"), "old-sid");
        assert!(!stored.expires_within(chrono::Duration::hours(3)));
        assert_eq!(fs::metadata(&session.file).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn refresh_finishes_even_if_the_caller_goes_away() {
        let (session, mock, _dir) = mock_session(Some(-10)).await;
        mock.token_replies.lock().unwrap().push_back(new_token(2));
        let caller = { let s = session.clone(); tokio::spawn(async move { s.fresh_session().await }) };
        while mock.token_forms.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        caller.abort();
        for _ in 0..200 {
            if session.read().unwrap().access_token() == "access-2" { return; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the rotated refresh token was lost");
    }

    #[tokio::test]
    async fn expired_answer_refreshes_and_retries_once() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        mock.token_replies.lock().unwrap().push_back(new_token(2));
        mock.on("tracks/1", 401, json!({"subStatus": 11003, "userMessage": "Expired token"}));
        mock.on("tracks/1", 200, json!({"id": 1}));
        assert_eq!(session.get("tracks/1", &[]).await.unwrap()["id"], 1);
        let calls = mock.api_calls.lock().unwrap().clone();
        assert_eq!(calls.last().unwrap(), &("tracks/1".to_string(), "Bearer access-2".to_string()));
    }

    #[tokio::test]
    async fn unavailable_asset_does_not_burn_a_refresh() {
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        mock.on("tracks/1", 401, json!({"subStatus": 4005, "userMessage": "Asset is not ready for playback"}));
        let err = session.get("tracks/1", &[]).await.unwrap_err();
        assert!(matches!(err, TidalError::Api { status: 401, .. }));
        assert!(mock.token_forms.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_early_refresh_keeps_a_token_that_still_works() {
        let (session, mock, _dir) = mock_session(Some(120)).await;
        mock.token_replies.lock().unwrap().push_back((503, json!({})));
        session.fresh_session().await.unwrap();
        assert_eq!(session.read().unwrap().access_token(), "access-1");
    }

    #[tokio::test]
    async fn dead_refresh_token_asks_for_login() {
        let (session, _mock, _dir) = mock_session(Some(-10)).await;
        assert_eq!(session.check().await, Err(TidalError::LoginRequired));
        let (session, _mock, _dir) = mock_session(None).await;
        assert_eq!(session.check().await, Err(TidalError::LoginRequired));
    }

    #[tokio::test]
    async fn rate_limit_and_abuse_answers_stop_further_requests() {
        for (status, body) in [(429, json!({})), (403, json!({"userMessage": "Abuse detected"}))] {
            let (session, mock, _dir) = mock_session(Some(3600)).await;
            mock.on("tracks/1", status, body);
            assert!(matches!(session.get("tracks/1", &[]).await, Err(TidalError::BackingOff(_))));
            let sent = mock.paths().len();
            assert!(matches!(session.get("tracks/1", &[]).await, Err(TidalError::BackingOff(_))));
            assert!(matches!(session.fresh_session().await, Err(TidalError::BackingOff(_))));
            assert_eq!(mock.paths().len(), sent);
        }
    }

    #[tokio::test]
    async fn device_login_waits_for_approval_then_saves_a_session() {
        let (session, mock, _dir) = mock_session(None).await;
        mock.token_replies.lock().unwrap().extend([
            (400, json!({"error": "authorization_pending"})),
            new_token(1),
        ]);
        let login = session.start_login().await.unwrap();
        assert_eq!((login.user_code.as_str(), login.url.as_str()), ("ABCDE", "link.tidal.com/ABCDE"));
        session.finish_login(&login).await.unwrap();
        session.check().await.unwrap();
        assert_eq!(session.read().unwrap().text("refresh_token"), "refresh-1");
    }

    #[tokio::test]
    async fn browser_login_sends_a_matching_verifier_and_saves_a_pkce_session() {
        // Starts logged in: an existing session must survive until the new one is ready.
        let (session, mock, _dir) = mock_session(Some(3600)).await;
        let login = session.start_browser_login().await.unwrap();
        let url = reqwest::Url::parse(&login.url).unwrap();
        let sent: HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(sent["client_id"], "pkce-id");
        assert_ne!(login.verifier, session.start_browser_login().await.unwrap().verifier);

        // Pasting the wrong thing costs nothing and can be retried.
        for wrong in ["", "hello", "https://tidal.com/android/login/auth", login.url.as_str()] {
            assert_eq!(session.finish_browser_login(&login, wrong).await, Err(TidalError::BadLoginAddress));
        }
        assert!(mock.token_forms.lock().unwrap().is_empty());
        assert_eq!(session.read().unwrap().access_token(), "access-1");

        mock.token_replies.lock().unwrap().push_back(new_token(2));
        let pasted = " https://tidal.com/android/login/auth?code=abc%2B1&state=na&lang=en\n";
        session.finish_browser_login(&login, pasted).await.unwrap();
        let form = mock.token_forms.lock().unwrap()[0].clone();
        assert_eq!((form["grant_type"].as_str(), form["code"].as_str()), ("authorization_code", "abc+1"));
        assert_eq!(URL_SAFE_NO_PAD.encode(Sha256::digest(&form["code_verifier"])), sent["code_challenge"]);
        assert_eq!(form["client_unique_key"], sent["client_unique_key"]);
        assert_eq!(session.read().unwrap().0["is_pkce"]["data"], true);
        assert_eq!(session.read().unwrap().access_token(), "access-2");
    }

    #[tokio::test]
    async fn pkce_sessions_refresh_with_the_pkce_client() {
        let (session, mock, _dir) = mock_session(None).await;
        let mut token = new_token(1);
        token.1["expires_in"] = 5.into();
        mock.token_replies.lock().unwrap().extend([token, new_token(2)]);
        let login = session.start_browser_login().await.unwrap();
        session.finish_browser_login(&login, "https://tidal.com/x?code=abc").await.unwrap();
        session.fresh_session().await.unwrap();
        let form = mock.token_forms.lock().unwrap()[1].clone();
        assert_eq!((form["client_id"].as_str(), form["client_secret"].as_str()), ("pkce-id", "pkce-secret"));
        assert_eq!(session.read().unwrap().0["is_pkce"]["data"], true);
    }

    #[tokio::test]
    async fn rejected_browser_login_keeps_the_current_session() {
        let (session, _mock, _dir) = mock_session(Some(3600)).await;
        let login = session.start_browser_login().await.unwrap();
        let result = session.finish_browser_login(&login, "https://tidal.com/x?code=used").await;
        assert!(matches!(result, Err(TidalError::Api { status: 400, .. })));
        session.check().await.unwrap();
    }

    #[tokio::test]
    async fn denied_login_stops_polling() {
        let (session, mock, _dir) = mock_session(None).await;
        mock.token_replies.lock().unwrap().push_back((400, json!({"error": "access_denied"})));
        let login = session.start_login().await.unwrap();
        assert!(session.finish_login(&login).await.is_err());
        assert_eq!(mock.token_forms.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn python_is_only_needed_for_the_first_login() {
        let (session, mock, dir) = mock_session(Some(-10)).await;
        session.oauth_client(false, false).await.unwrap();
        let saved = dir.0.join("oauth_client.json");
        assert_eq!(fs::metadata(&saved).unwrap().permissions().mode() & 0o777, 0o600);

        let no_python = Session::with("/nonexistent/python".into(), session.file.clone(), session.endpoints.clone());
        mock.token_replies.lock().unwrap().push_back(new_token(2));
        Arc::new(no_python).fresh_session().await.unwrap();
        assert_eq!(mock.token_forms.lock().unwrap()[0]["client_secret"], "device-secret");

        let no_python = Session::with("/nonexistent/python".into(), session.file.clone(), session.endpoints.clone());
        assert!(no_python.start_browser_login().await.unwrap().url.contains("client_id=pkce-id"));
        fs::remove_file(saved).unwrap();
        assert!(matches!(no_python.start_browser_login().await, Err(TidalError::Other(_))));
    }
}
