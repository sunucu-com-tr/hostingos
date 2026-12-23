//! Database backups to the owner's own Google Drive (`backup.*` settings,
//! the `database_backup` task).
//!
//! | Setting | Value |
//! |---|---|
//! | `backup.drive_client_id` | OAuth client id of the owner's Google Cloud project |
//! | `backup.drive_client_secret` | its client secret, sealed with [`secret_aad`], base64 |
//! | `backup.drive_token` | the refresh token of the connected account, sealed, base64 |
//! | `backup.drive_account` | e-mail address of the connected account (shown in the admin) |
//! | `backup.drive_folder` | id of the Drive folder the dumps go to |
//! | `backup.drive_pending` | `{state, at}` of a consent that has been started |
//! | `backup.enabled` | run the nightly backup |
//! | `backup.keep` | dumps kept in the folder (default [`DEFAULT_KEEP`]) |
//! | `backup.requested` | a manual run was asked for (cleared by the run) |
//! | `backup.state` | outcome of the last run: `{at, ok, message, file, size}` |
//!
//! The scope is `drive.file`: the server sees only the files it created,
//! never the rest of the Drive. A run dumps the database with `pg_dump`
//! (custom format) into the temporary directory, uploads the file in chunks
//! and removes the oldest dumps beyond `backup.keep`.
//!
//! The dump holds the whole database, so only the admin of a
//! single-company installation offers the feature (`hos-web` serves the
//! page there and nowhere else); without a connection the task does nothing.

use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Utc};
use hos_core::ids::TenantId;
use hos_core::{CoreError, IntegrationError};
use hos_db::repo::platform;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt as _;

use crate::notify::StaffText;
use crate::{Billing, BillingResult};

/// OAuth client id setting.
pub const CLIENT_ID_KEY: &str = "backup.drive_client_id";
/// Sealed OAuth client secret setting.
pub const CLIENT_SECRET_KEY: &str = "backup.drive_client_secret";
/// Sealed refresh token setting.
pub const TOKEN_KEY: &str = "backup.drive_token";
/// Connected account setting.
pub const ACCOUNT_KEY: &str = "backup.drive_account";
/// Drive folder id setting.
pub const FOLDER_KEY: &str = "backup.drive_folder";
/// Started consent setting.
pub const PENDING_KEY: &str = "backup.drive_pending";
/// Nightly backup on/off setting.
pub const ENABLED_KEY: &str = "backup.enabled";
/// Kept dumps setting.
pub const KEEP_KEY: &str = "backup.keep";
/// Manual run flag.
pub const REQUESTED_KEY: &str = "backup.requested";
/// Last run outcome setting.
pub const STATE_KEY: &str = "backup.state";

/// Dumps kept when `backup.keep` is not set.
pub const DEFAULT_KEEP: i64 = 30;
/// Largest accepted `backup.keep`.
pub const MAX_KEEP: i64 = 365;
/// Name of the Drive folder created on connect.
pub const FOLDER_NAME: &str = "HostingOS yedekleri";
/// How long a started consent stays valid.
const PENDING_MINUTES: i64 = 15;
/// How long `pg_dump` may run.
const DUMP_TIMEOUT: Duration = Duration::from_secs(25 * 60);

/// Google's consent page.
pub const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
/// Google OAuth 2.0 token endpoint.
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// Drive API root.
pub const API_URL: &str = "https://www.googleapis.com/drive/v3";
/// Drive upload root.
pub const UPLOAD_URL: &str = "https://www.googleapis.com/upload/drive/v3";
/// Only files created by this application.
pub const SCOPE: &str = "https://www.googleapis.com/auth/drive.file";
/// Upload chunk (a multiple of 256 KiB, as Drive requires).
const CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// AAD of the sealed client secret and refresh token.
pub fn secret_aad(tenant_id: TenantId) -> Vec<u8> {
    let mut out = b"hos:backup-drive:".to_vec();
    out.extend_from_slice(tenant_id.as_uuid().as_bytes());
    out
}

/// Outcome of the last run (`backup.state`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupState {
    /// When it ran (RFC 3339).
    #[serde(default)]
    pub at: String,
    /// Whether it succeeded.
    #[serde(default)]
    pub ok: bool,
    /// Error text of a failed run.
    #[serde(default)]
    pub message: String,
    /// Name of the uploaded file.
    #[serde(default)]
    pub file: String,
    /// Its size in bytes.
    #[serde(default)]
    pub size: i64,
}

/// What the admin shows about the backup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackupStatus {
    /// OAuth client id (empty = not entered).
    pub client_id: String,
    /// A client secret is stored.
    pub has_secret: bool,
    /// Connected Google account (empty = not connected).
    pub account: String,
    /// Drive folder id.
    pub folder: String,
    /// The nightly backup is on.
    pub enabled: bool,
    /// Dumps kept.
    pub keep: i64,
    /// Last run, if any.
    pub state: Option<BackupState>,
    /// `pg_dump` is installed on this server.
    pub pg_dump: bool,
}

impl BackupStatus {
    /// An account is connected.
    pub fn connected(&self) -> bool {
        !self.account.is_empty() && !self.folder.is_empty()
    }
}

/// A file in the backup folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct DriveFile {
    /// Drive id.
    #[serde(default)]
    pub id: String,
    /// File name.
    #[serde(default)]
    pub name: String,
    /// Size in bytes (Drive sends it as a string).
    #[serde(default, deserialize_with = "size_from_text")]
    pub size: i64,
    /// Creation time (RFC 3339).
    #[serde(default, rename = "createdTime")]
    pub created: String,
}

fn size_from_text<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    let v = Value::deserialize(d)?;
    Ok(match v {
        Value::String(s) => s.parse().unwrap_or(0),
        Value::Number(n) => n.as_i64().unwrap_or(0),
        _ => 0,
    })
}

/// Tokens returned by the code exchange.
#[derive(Debug, Clone, Deserialize)]
pub struct Tokens {
    /// Short-lived access token.
    pub access_token: String,
    /// Long-lived refresh token (only with `access_type=offline`).
    #[serde(default)]
    pub refresh_token: Option<String>,
}

/// Google Drive client (OAuth 2.0 of a user account, `drive.file` scope).
#[derive(Debug, Clone)]
pub struct DriveClient {
    http: reqwest::Client,
    auth_url: String,
    token_url: String,
    api_url: String,
    upload_url: String,
    chunk: usize,
}

impl DriveClient {
    /// Client for Google's endpoints.
    pub fn new() -> Result<Self, IntegrationError> {
        Self::with_endpoints(AUTH_URL, TOKEN_URL, API_URL, UPLOAD_URL)
    }

    /// Client for specific endpoints (tests).
    pub fn with_endpoints(
        auth_url: impl Into<String>,
        token_url: impl Into<String>,
        api_url: impl Into<String>,
        upload_url: impl Into<String>,
    ) -> Result<Self, IntegrationError> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!(
                "HostingOS/",
                env!("CARGO_PKG_VERSION"),
                " (backup)"
            ))
            .build()
            .map_err(|e| IntegrationError::Transport(e.to_string()))?;
        Ok(Self {
            http,
            auth_url: auth_url.into(),
            token_url: token_url.into(),
            api_url: api_url.into(),
            upload_url: upload_url.into(),
            chunk: CHUNK_BYTES,
        })
    }

    /// Upload chunk size in bytes (tests).
    #[must_use]
    pub fn with_chunk(mut self, bytes: usize) -> Self {
        self.chunk = bytes.max(1);
        self
    }

    fn online() -> Result<(), IntegrationError> {
        if hos_core::net::is_offline() {
            return Err(IntegrationError::Config(
                "outgoing connections are disabled".into(),
            ));
        }
        Ok(())
    }

    /// The consent page for `client_id` (offline access, so a refresh token
    /// is returned; `prompt=consent` makes Google return one every time).
    pub fn consent_url(&self, client_id: &str, redirect_uri: &str, state: &str) -> String {
        let mut url = url::Url::parse(&self.auth_url)
            .unwrap_or_else(|_| url::Url::parse(AUTH_URL).expect("constant URL"));
        url.query_pairs_mut()
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("scope", SCOPE)
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent")
            .append_pair("state", state);
        url.into()
    }

    async fn token_request(&self, form: &[(&str, &str)]) -> Result<Tokens, IntegrationError> {
        Self::online()?;
        let res = self
            .http
            .post(&self.token_url)
            .form(form)
            .send()
            .await
            .map_err(|e| IntegrationError::Transport(e.to_string()))?;
        let status = res.status();
        if !status.is_success() {
            return Err(api_error(
                status.as_u16(),
                &res.text().await.unwrap_or_default(),
            ));
        }
        res.json()
            .await
            .map_err(|e| IntegrationError::Transport(e.to_string()))
    }

    /// Exchanges the authorisation code of the consent for tokens.
    pub async fn exchange_code(
        &self,
        client_id: &str,
        client_secret: &str,
        code: &str,
        redirect_uri: &str,
    ) -> Result<Tokens, IntegrationError> {
        self.token_request(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code),
            ("redirect_uri", redirect_uri),
        ])
        .await
    }

    /// A fresh access token (valid ~1 hour).
    pub async fn access_token(
        &self,
        client_id: &str,
        client_secret: &str,
        refresh_token: &str,
    ) -> Result<String, IntegrationError> {
        Ok(self
            .token_request(&[
                ("grant_type", "refresh_token"),
                ("client_id", client_id),
                ("client_secret", client_secret),
                ("refresh_token", refresh_token),
            ])
            .await?
            .access_token)
    }

    async fn json(
        &self,
        req: reqwest::RequestBuilder,
        token: &str,
    ) -> Result<Value, IntegrationError> {
        Self::online()?;
        let res = req
            .bearer_auth(token)
            .send()
            .await
            .map_err(|e| IntegrationError::Transport(e.to_string()))?;
        let status = res.status();
        let body = res.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(api_error(status.as_u16(), &body));
        }
        if body.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&body).map_err(|e| IntegrationError::Transport(e.to_string()))
    }

    /// E-mail address of the connected account.
    pub async fn account_email(&self, token: &str) -> Result<String, IntegrationError> {
        let v = self
            .json(
                self.http
                    .get(format!("{}/about", self.api_url))
                    .query(&[("fields", "user(emailAddress)")]),
                token,
            )
            .await?;
        Ok(v.pointer("/user/emailAddress")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned())
    }

    /// Creates a folder in the root of the Drive and returns its id.
    pub async fn create_folder(&self, token: &str, name: &str) -> Result<String, IntegrationError> {
        let v = self
            .json(
                self.http
                    .post(format!("{}/files", self.api_url))
                    .query(&[("fields", "id")])
                    .json(&json!({
                        "name": name,
                        "mimeType": "application/vnd.google-apps.folder",
                    })),
                token,
            )
            .await?;
        v.get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| IntegrationError::Transport("Google returned no folder id".into()))
    }

    /// Whether the folder still exists (not deleted, not in the bin).
    pub async fn folder_exists(&self, token: &str, id: &str) -> Result<bool, IntegrationError> {
        let res = self
            .json(
                self.http
                    .get(format!("{}/files/{id}", self.api_url))
                    .query(&[("fields", "id,trashed")]),
                token,
            )
            .await;
        match res {
            Ok(v) => Ok(!v.get("trashed").and_then(Value::as_bool).unwrap_or(false)),
            Err(IntegrationError::NotFound(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Files of the folder, newest first.
    pub async fn list(
        &self,
        token: &str,
        folder: &str,
    ) -> Result<Vec<DriveFile>, IntegrationError> {
        #[derive(Deserialize)]
        struct Page {
            #[serde(default)]
            files: Vec<DriveFile>,
        }
        let q = format!(
            "'{}' in parents and trashed = false",
            folder.replace('\'', "")
        );
        let v = self
            .json(
                self.http.get(format!("{}/files", self.api_url)).query(&[
                    ("q", q.as_str()),
                    ("fields", "files(id,name,size,createdTime)"),
                    ("orderBy", "createdTime desc"),
                    ("pageSize", "1000"),
                ]),
                token,
            )
            .await?;
        let page: Page =
            serde_json::from_value(v).map_err(|e| IntegrationError::Transport(e.to_string()))?;
        Ok(page.files)
    }

    /// Deletes a file for good.
    pub async fn delete(&self, token: &str, id: &str) -> Result<(), IntegrationError> {
        self.json(
            self.http.delete(format!("{}/files/{id}", self.api_url)),
            token,
        )
        .await
        .map(|_| ())
    }

    /// Uploads `path` as `name` into `folder` (resumable upload, one chunk
    /// in memory at a time).
    pub async fn upload(
        &self,
        token: &str,
        folder: &str,
        name: &str,
        path: &Path,
    ) -> Result<DriveFile, IntegrationError> {
        Self::online()?;
        let io = |e: std::io::Error| IntegrationError::Transport(format!("reading the dump: {e}"));
        let mut file = tokio::fs::File::open(path).await.map_err(io)?;
        let size = file.metadata().await.map_err(io)?.len();
        if size == 0 {
            return Err(IntegrationError::InvalidInput("the dump is empty".into()));
        }
        let start = self
            .http
            .post(format!("{}/files", self.upload_url))
            .query(&[
                ("uploadType", "resumable"),
                ("fields", "id,name,size,createdTime"),
            ])
            .bearer_auth(token)
            .header("X-Upload-Content-Type", "application/octet-stream")
            .header("X-Upload-Content-Length", size.to_string())
            .json(&json!({"name": name, "parents": [folder]}))
            .send()
            .await
            .map_err(|e| IntegrationError::Transport(e.to_string()))?;
        let status = start.status();
        if !status.is_success() {
            return Err(api_error(
                status.as_u16(),
                &start.text().await.unwrap_or_default(),
            ));
        }
        let session = start
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .ok_or_else(|| {
                IntegrationError::Transport("Google returned no upload address".into())
            })?;

        let mut sent: u64 = 0;
        loop {
            let want = usize::try_from((size - sent).min(self.chunk as u64)).unwrap_or(self.chunk);
            let mut buf = vec![0u8; want];
            file.read_exact(&mut buf).await.map_err(io)?;
            let last = sent + want as u64;
            let res = self
                .http
                .put(&session)
                .header(
                    reqwest::header::CONTENT_RANGE,
                    format!("bytes {sent}-{}/{size}", last - 1),
                )
                .body(buf)
                .send()
                .await
                .map_err(|e| IntegrationError::Transport(e.to_string()))?;
            let status = res.status();
            sent = last;
            if status.as_u16() == 308 && sent < size {
                continue;
            }
            let body = res.text().await.unwrap_or_default();
            if !status.is_success() {
                return Err(api_error(status.as_u16(), &body));
            }
            return serde_json::from_str(&body)
                .map_err(|e| IntegrationError::Transport(e.to_string()));
        }
    }
}

/// Maps an HTTP failure to an error with Google's message (shortened; never
/// contains a secret or a token).
fn api_error(status: u16, body: &str) -> IntegrationError {
    let v = serde_json::from_str::<Value>(body).unwrap_or(Value::Null);
    let code = v.get("error").and_then(Value::as_str).unwrap_or_default();
    let message = v
        .pointer("/error/message")
        .or_else(|| v.get("error_description"))
        .or_else(|| v.get("error"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let message: String = message.chars().take(300).collect();
    match (status, code) {
        (_, "invalid_grant") => IntegrationError::Auth(format!(
            "Google no longer accepts this connection, connect the account again: {message}"
        )),
        (_, "invalid_client" | "unauthorized_client") => IntegrationError::Auth(format!(
            "Google rejected the client id or the client secret: {message}"
        )),
        (401, _) => IntegrationError::Auth(format!("Google rejected the request: {message}")),
        (404, _) => IntegrationError::NotFound(message),
        (403, _) => IntegrationError::Config(format!("Google refused the request: {message}")),
        (400, _) => IntegrationError::Config(format!("Google rejected the request: {message}")),
        _ => IntegrationError::Transport(format!("Google answered {status}: {message}")),
    }
}

fn text(v: Option<Value>) -> String {
    v.and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn not_connected() -> CoreError {
    CoreError::Validation("Google Drive is not connected".into())
}

/// File name of a dump made at `now` (UTC).
pub fn dump_name(now: DateTime<Utc>) -> String {
    format!("hostingos-{}.dump", now.format("%Y-%m-%d-%H%M"))
}

/// Whether `name` is one of our dumps (pruning never touches other files).
fn is_dump(name: &str) -> bool {
    name.starts_with("hostingos-") && name.ends_with(".dump")
}

/// The dumps to delete so that `keep` remain (`files` newest first).
fn surplus(files: &[DriveFile], keep: i64) -> Vec<&DriveFile> {
    let keep = usize::try_from(keep.max(1)).unwrap_or(1);
    files
        .iter()
        .filter(|f| is_dump(&f.name))
        .skip(keep)
        .collect()
}

/// Dumps the database into `file` with `pg_dump` (custom format). The
/// connection settings go through `PG*` variables, never the command line.
async fn pg_dump(binary: &Path, database_url: &str, file: &Path) -> BillingResult<u64> {
    let env = hos_update::backup::pg_env(database_url)
        .map_err(|e| CoreError::Internal(format!("database URL: {e}")))?;
    let mut c = tokio::process::Command::new(binary);
    c.arg("--format=custom")
        .arg("--no-owner")
        .arg("--file")
        .arg(file)
        .env_remove("DATABASE_URL")
        .env_remove("DATABASE_URL_DIRECT")
        .envs(env)
        .kill_on_drop(true);
    let out = tokio::time::timeout(DUMP_TIMEOUT, c.output())
        .await
        .map_err(|_| CoreError::Internal("pg_dump timed out".into()))?
        .map_err(|e| CoreError::Internal(format!("starting pg_dump: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = err.lines().filter(|l| !l.trim().is_empty()).collect();
        return Err(CoreError::Internal(format!(
            "pg_dump failed: {}",
            tail[tail.len().saturating_sub(3)..].join(" | ")
        )));
    }
    let size = tokio::fs::metadata(file)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    if size == 0 {
        return Err(CoreError::Internal("pg_dump wrote an empty file".into()));
    }
    Ok(size)
}

/// Removes the temporary dump when the run ends, however it ends.
struct TempDump(PathBuf);

impl Drop for TempDump {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

impl Billing {
    /// What is stored about the backup (never a secret).
    pub async fn backup_status(&self, tenant_id: TenantId) -> BillingResult<BackupStatus> {
        let mut map = platform::get_settings(self.pool(), tenant_id, "backup.").await?;
        let keep = map
            .remove(KEEP_KEY)
            .and_then(|v| v.as_i64())
            .filter(|k| (1..=MAX_KEEP).contains(k))
            .unwrap_or(DEFAULT_KEEP);
        Ok(BackupStatus {
            client_id: text(map.remove(CLIENT_ID_KEY)),
            has_secret: !text(map.remove(CLIENT_SECRET_KEY)).is_empty(),
            account: text(map.remove(ACCOUNT_KEY)),
            folder: text(map.remove(FOLDER_KEY)),
            enabled: map
                .remove(ENABLED_KEY)
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            keep,
            state: map
                .remove(STATE_KEY)
                .and_then(|v| serde_json::from_value(v).ok()),
            pg_dump: hos_update::backup::find_in_path("pg_dump").is_some(),
        })
    }

    async fn backup_seal(&self, tenant_id: TenantId, key: &str, plain: &str) -> BillingResult<()> {
        let sealed = self
            .secret_box()
            .encrypt(plain.as_bytes(), &secret_aad(tenant_id))?;
        platform::set_setting(self.pool(), tenant_id, key, &json!(STANDARD.encode(sealed))).await?;
        Ok(())
    }

    async fn backup_open(&self, tenant_id: TenantId, key: &str) -> BillingResult<String> {
        let sealed = text(platform::get_setting(self.pool(), tenant_id, key).await?);
        if sealed.is_empty() {
            return Err(not_connected());
        }
        let bytes = STANDARD.decode(sealed).map_err(|_| not_connected())?;
        let plain = self.secret_box().decrypt(&bytes, &secret_aad(tenant_id))?;
        String::from_utf8(plain).map_err(|_| not_connected())
    }

    /// Stores the OAuth client and returns Google's consent page for it.
    /// An empty `client_secret` keeps the stored one.
    pub async fn backup_begin_connect(
        &self,
        tenant_id: TenantId,
        client_id: &str,
        client_secret: &str,
        redirect_uri: &str,
    ) -> BillingResult<String> {
        let client_id = client_id.trim();
        if client_id.is_empty() || client_id.len() > 200 || client_id.contains(char::is_whitespace)
        {
            return Err(CoreError::Validation("the client id is not valid".into()));
        }
        let secret = client_secret.trim();
        if secret.is_empty() {
            // Must already be stored.
            self.backup_open(tenant_id, CLIENT_SECRET_KEY)
                .await
                .map_err(|_| CoreError::Validation("the client secret is missing".into()))?;
        } else {
            if secret.len() > 200 {
                return Err(CoreError::Validation(
                    "the client secret is not valid".into(),
                ));
            }
            self.backup_seal(tenant_id, CLIENT_SECRET_KEY, secret)
                .await?;
        }
        platform::set_setting(self.pool(), tenant_id, CLIENT_ID_KEY, &json!(client_id)).await?;
        let state = hos_core::crypto::random_bytes::<24>()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        platform::set_setting(
            self.pool(),
            tenant_id,
            PENDING_KEY,
            &json!({"state": state, "at": Utc::now().to_rfc3339()}),
        )
        .await?;
        Ok(DriveClient::new()?.consent_url(client_id, redirect_uri, &state))
    }

    /// Finishes the consent: checks `state`, exchanges `code`, creates the
    /// backup folder and stores the connection.
    pub async fn backup_finish_connect(
        &self,
        tenant_id: TenantId,
        client: &DriveClient,
        state: &str,
        code: &str,
        redirect_uri: &str,
    ) -> BillingResult<BackupStatus> {
        let pending = platform::get_setting(self.pool(), tenant_id, PENDING_KEY)
            .await?
            .unwrap_or(Value::Null);
        platform::delete_setting(self.pool(), tenant_id, PENDING_KEY).await?;
        let expected = pending.get("state").and_then(Value::as_str).unwrap_or("");
        let fresh = pending
            .get("at")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .is_some_and(|t| {
                Utc::now().signed_duration_since(t) < chrono::Duration::minutes(PENDING_MINUTES)
            });
        if expected.is_empty() || !fresh || expected != state || code.trim().is_empty() {
            return Err(CoreError::Validation(
                "the connection attempt has expired, start it again".into(),
            ));
        }
        let status = self.backup_status(tenant_id).await?;
        let secret = self.backup_open(tenant_id, CLIENT_SECRET_KEY).await?;
        let tokens = client
            .exchange_code(&status.client_id, &secret, code.trim(), redirect_uri)
            .await?;
        let refresh = tokens.refresh_token.filter(|t| !t.is_empty()).ok_or_else(|| {
            IntegrationError::Config(
                "Google returned no long-lived permission; remove the application's access in the Google account and connect again".into(),
            )
        })?;
        let account = client.account_email(&tokens.access_token).await?;
        let folder = client
            .create_folder(&tokens.access_token, FOLDER_NAME)
            .await?;
        self.backup_seal(tenant_id, TOKEN_KEY, &refresh).await?;
        platform::set_setting(self.pool(), tenant_id, ACCOUNT_KEY, &json!(account)).await?;
        platform::set_setting(self.pool(), tenant_id, FOLDER_KEY, &json!(folder)).await?;
        if platform::get_setting(self.pool(), tenant_id, ENABLED_KEY)
            .await?
            .is_none()
        {
            platform::set_setting(self.pool(), tenant_id, ENABLED_KEY, &json!(true)).await?;
        }
        self.backup_status(tenant_id).await
    }

    /// Forgets the connection (the files stay in the Drive).
    pub async fn backup_disconnect(&self, tenant_id: TenantId) -> BillingResult<()> {
        for key in [
            TOKEN_KEY,
            ACCOUNT_KEY,
            FOLDER_KEY,
            PENDING_KEY,
            REQUESTED_KEY,
            ENABLED_KEY,
        ] {
            platform::delete_setting(self.pool(), tenant_id, key).await?;
        }
        Ok(())
    }

    /// Nightly backup on/off and the number of dumps kept.
    pub async fn backup_set_schedule(
        &self,
        tenant_id: TenantId,
        enabled: bool,
        keep: i64,
    ) -> BillingResult<()> {
        if !(1..=MAX_KEEP).contains(&keep) {
            return Err(CoreError::Validation(format!(
                "the number of backups kept must be between 1 and {MAX_KEEP}"
            )));
        }
        platform::set_setting(self.pool(), tenant_id, ENABLED_KEY, &json!(enabled)).await?;
        platform::set_setting(self.pool(), tenant_id, KEEP_KEY, &json!(keep)).await?;
        Ok(())
    }

    /// Marks a manual run as asked for (the job then runs although the
    /// nightly backup may be off).
    pub async fn backup_request(&self, tenant_id: TenantId) -> BillingResult<()> {
        let status = self.backup_status(tenant_id).await?;
        if !status.connected() {
            return Err(not_connected());
        }
        platform::set_setting(self.pool(), tenant_id, REQUESTED_KEY, &json!(true)).await?;
        Ok(())
    }

    async fn backup_token(
        &self,
        tenant_id: TenantId,
        client: &DriveClient,
        status: &BackupStatus,
    ) -> BillingResult<String> {
        let secret = self.backup_open(tenant_id, CLIENT_SECRET_KEY).await?;
        let refresh = self.backup_open(tenant_id, TOKEN_KEY).await?;
        Ok(client
            .access_token(&status.client_id, &secret, &refresh)
            .await?)
    }

    /// The dumps in the Drive folder, newest first.
    pub async fn backup_files(
        &self,
        tenant_id: TenantId,
        client: &DriveClient,
    ) -> BillingResult<Vec<DriveFile>> {
        let status = self.backup_status(tenant_id).await?;
        if !status.connected() {
            return Ok(Vec::new());
        }
        let token = self.backup_token(tenant_id, client, &status).await?;
        Ok(client.list(&token, &status.folder).await?)
    }

    /// The `database_backup` task: dumps the database and uploads it when
    /// the nightly backup is on or a manual run was asked for. The outcome
    /// is stored in `backup.state`; a failure is recorded there, reported to
    /// the staff and is not an error of the task.
    pub async fn database_backup(&self, tenant_id: TenantId) -> BillingResult<Value> {
        let status = self.backup_status(tenant_id).await?;
        let requested = platform::delete_setting(self.pool(), tenant_id, REQUESTED_KEY).await?;
        if !status.connected() || !(status.enabled || requested) {
            return Ok(json!({"ran": false}));
        }
        let now = Utc::now();
        let outcome = async {
            let binary = hos_update::backup::find_in_path("pg_dump").ok_or_else(|| {
                CoreError::Validation("pg_dump is not installed on this server".into())
            })?;
            let url = std::env::var("DATABASE_URL_DIRECT")
                .ok()
                .filter(|u| !u.trim().is_empty())
                .or_else(|| std::env::var("DATABASE_URL").ok())
                .ok_or_else(|| CoreError::Internal("DATABASE_URL is not set".into()))?;
            let name = dump_name(now);
            let tmp = TempDump(
                std::env::temp_dir().join(format!("hos-backup-{}.dump", uuid::Uuid::now_v7())),
            );
            pg_dump(&binary, &url, &tmp.0).await?;
            self.backup_upload(tenant_id, &DriveClient::new()?, &status, &tmp.0, &name)
                .await
        }
        .await;
        let state = match &outcome {
            Ok(file) => BackupState {
                at: now.to_rfc3339(),
                ok: true,
                message: String::new(),
                file: file.name.clone(),
                size: file.size,
            },
            Err(e) => BackupState {
                at: now.to_rfc3339(),
                ok: false,
                message: e.to_string().chars().take(400).collect(),
                file: String::new(),
                size: 0,
            },
        };
        platform::set_setting(self.pool(), tenant_id, STATE_KEY, &json!(state)).await?;
        if let Err(e) = &outcome {
            tracing::warn!(%tenant_id, error = %e, "database backup failed");
            let mut conn = self.pool().acquire().await?;
            self.notify_staff(
                &mut conn,
                tenant_id,
                "backup.failed",
                &StaffText::new("Veritabanı yedeği alınamadı", "The database backup failed"),
                Some(&StaffText::same(state.message.clone())),
                Some("/admin/settings/backup"),
                &json!({}),
            )
            .await?;
        }
        Ok(json!({"ran": true, "state": state}))
    }

    /// Uploads a finished dump and removes the oldest ones beyond
    /// `backup.keep`. A folder that was deleted in the Drive is created
    /// again.
    pub async fn backup_upload(
        &self,
        tenant_id: TenantId,
        client: &DriveClient,
        status: &BackupStatus,
        path: &Path,
        name: &str,
    ) -> BillingResult<DriveFile> {
        let token = self.backup_token(tenant_id, client, status).await?;
        let mut folder = status.folder.clone();
        if !client.folder_exists(&token, &folder).await? {
            folder = client.create_folder(&token, FOLDER_NAME).await?;
            platform::set_setting(self.pool(), tenant_id, FOLDER_KEY, &json!(folder)).await?;
        }
        let mut file = client.upload(&token, &folder, name, path).await?;
        if file.size == 0 {
            file.size = tokio::fs::metadata(path)
                .await
                .ok()
                .and_then(|m| i64::try_from(m.len()).ok())
                .unwrap_or(0);
        }
        if file.name.is_empty() {
            file.name = name.to_owned();
        }
        // Pruning is best effort: the new dump is already safe.
        match client.list(&token, &folder).await {
            Ok(files) => {
                for old in surplus(&files, status.keep) {
                    if let Err(e) = client.delete(&token, &old.id).await {
                        tracing::warn!(%tenant_id, file = %old.name, error = %e, "old backup not deleted");
                    }
                }
            }
            Err(e) => tracing::warn!(%tenant_id, error = %e, "backup folder not listed"),
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use wiremock::matchers::{body_string_contains, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn file(name: &str) -> DriveFile {
        DriveFile {
            id: name.to_owned(),
            name: name.to_owned(),
            ..DriveFile::default()
        }
    }

    #[test]
    fn pruning_keeps_the_newest_dumps_and_foreign_files() {
        let files = vec![
            file("hostingos-2026-12-03-0330.dump"),
            file("notes.txt"),
            file("hostingos-2026-12-02-0330.dump"),
            file("hostingos-2026-12-01-0330.dump"),
        ];
        let old: Vec<_> = surplus(&files, 2).into_iter().map(|f| &f.name).collect();
        assert_eq!(old, ["hostingos-2026-12-01-0330.dump"]);
        assert!(surplus(&files, 30).is_empty());
        // Never everything.
        assert_eq!(surplus(&files, 0).len(), 2);
    }

    #[test]
    fn errors_name_the_cause_without_secrets() {
        let e = api_error(
            400,
            r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#,
        );
        assert!(
            matches!(&e, IntegrationError::Auth(m) if m.contains("connect the account again")),
            "{e}"
        );
        let e = api_error(404, r#"{"error":{"message":"File not found: x."}}"#);
        assert!(matches!(e, IntegrationError::NotFound(_)));
    }

    #[test]
    fn consent_asks_for_offline_access_to_own_files_only() {
        let url = DriveClient::new().unwrap().consent_url(
            "id.apps.googleusercontent.com",
            "https://example.com/admin/settings/backup/callback",
            "abc",
        );
        assert!(url.starts_with(AUTH_URL));
        assert!(url.contains("access_type=offline"));
        assert!(url.contains("drive.file"));
        assert!(url.contains("state=abc"));
        assert!(!url.contains("auth%2Fdrive&"));
    }

    #[tokio::test]
    async fn uploads_in_chunks_lists_and_deletes() {
        let server = MockServer::start().await;
        let base = server.uri();
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token": "at-1"})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/upload/files"))
            .and(query_param("uploadType", "resumable"))
            .and(header("authorization", "Bearer at-1"))
            .and(header("x-upload-content-length", "10"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Location", format!("{base}/session/1").as_str()),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session/1"))
            .and(header("content-range", "bytes 0-3/10"))
            .respond_with(ResponseTemplate::new(308))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session/1"))
            .and(header("content-range", "bytes 4-7/10"))
            .respond_with(ResponseTemplate::new(308))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session/1"))
            .and(header("content-range", "bytes 8-9/10"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "f1", "name": "hostingos-x.dump", "size": "10"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"files": [
                {"id": "f1", "name": "hostingos-x.dump", "size": "10", "createdTime": "2026-12-23T03:30:00Z"}
            ]})))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/api/files/f1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let client = DriveClient::with_endpoints(
            format!("{base}/auth"),
            format!("{base}/token"),
            format!("{base}/api"),
            format!("{base}/upload"),
        )
        .unwrap()
        .with_chunk(4);
        let token = client
            .access_token("id", "secret", "refresh")
            .await
            .unwrap();
        assert_eq!(token, "at-1");

        let dump =
            std::env::temp_dir().join(format!("hos-backup-test-{}.dump", uuid::Uuid::now_v7()));
        std::fs::write(&dump, b"0123456789").unwrap();
        let uploaded = client
            .upload(&token, "folder", "hostingos-x.dump", &dump)
            .await;
        std::fs::remove_file(&dump).unwrap();
        let uploaded = uploaded.unwrap();
        assert_eq!((uploaded.id.as_str(), uploaded.size), ("f1", 10));

        let files = client.list(&token, "folder").await.unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].created, "2026-12-23T03:30:00Z");
        client.delete(&token, "f1").await.unwrap();
    }
}
