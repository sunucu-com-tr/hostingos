//! Google Search Console client (Search Analytics API, read only).
//!
//! Authentication is a Google Cloud **service account**: the owner creates
//! one, enables the "Google Search Console API" in that project, downloads
//! the JSON key and adds the account's e-mail address as a user of the
//! Search Console property. [`ServiceAccount::parse`] reads that JSON;
//! [`SearchConsoleClient`] signs a short-lived JWT (RS256) with the private
//! key, exchanges it for an access token and queries the API.
//!
//! The token endpoint is fixed ([`TOKEN_URL`]): the `token_uri` of the key
//! file is ignored, so a crafted file cannot make the server call another
//! host. Nothing is sent in offline (demo) mode.

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use chrono::NaiveDate;
use hos_core::IntegrationError;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde::Deserialize;
use serde_json::json;

/// Google OAuth 2.0 token endpoint.
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// Search Console API root.
pub const API_URL: &str = "https://www.googleapis.com/webmasters/v3";
/// Read-only scope.
pub const SCOPE: &str = "https://www.googleapis.com/auth/webmasters.readonly";
/// Rows per request (API maximum).
pub const PAGE_SIZE: usize = 25_000;
/// Largest accepted key file.
const MAX_KEY_BYTES: usize = 16 * 1024;

/// The parts of a service-account key file that are used.
#[derive(Clone)]
pub struct ServiceAccount {
    /// `…@….iam.gserviceaccount.com`.
    pub client_email: String,
    /// PKCS#8 private key (DER).
    key_der: Vec<u8>,
}

impl std::fmt::Debug for ServiceAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceAccount")
            .field("client_email", &self.client_email)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct KeyFile {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    client_email: String,
    #[serde(default)]
    private_key: String,
}

impl ServiceAccount {
    /// Parses the JSON key file downloaded from Google Cloud.
    pub fn parse(json: &str) -> Result<Self, IntegrationError> {
        let bad = |m: &str| IntegrationError::InvalidInput(m.to_owned());
        if json.len() > MAX_KEY_BYTES {
            return Err(bad("the key file is too large"));
        }
        let file: KeyFile =
            serde_json::from_str(json.trim()).map_err(|_| bad("the key is not valid JSON"))?;
        if file.kind != "service_account" {
            return Err(bad("the key is not a service account key"));
        }
        if !file.client_email.contains('@') || file.client_email.len() > 320 {
            return Err(bad("the key has no client_email"));
        }
        let body: String = file
            .private_key
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect::<Vec<_>>()
            .concat();
        let key_der = STANDARD
            .decode(body.trim())
            .map_err(|_| bad("the private key of the key file cannot be read"))?;
        RsaKeyPair::from_pkcs8(&key_der)
            .map_err(|_| bad("the private key of the key file is not an RSA key"))?;
        Ok(Self {
            client_email: file.client_email,
            key_der,
        })
    }

    /// A signed JWT bearer assertion for `audience`, valid for ten minutes
    /// from `now` (Unix seconds).
    fn assertion(&self, audience: &str, now: i64) -> Result<String, IntegrationError> {
        let enc = |v: &serde_json::Value| URL_SAFE_NO_PAD.encode(v.to_string());
        let head = enc(&json!({"alg": "RS256", "typ": "JWT"}));
        let claims = enc(&json!({
            "iss": self.client_email,
            "scope": SCOPE,
            "aud": audience,
            "iat": now,
            "exp": now + 600,
        }));
        let signing_input = format!("{head}.{claims}");
        let fail =
            || IntegrationError::Config("signing with the service account key failed".into());
        let pair = RsaKeyPair::from_pkcs8(&self.key_der).map_err(|_| fail())?;
        let mut sig = vec![0; pair.public().modulus_len()];
        pair.sign(
            &RSA_PKCS1_SHA256,
            &ring::rand::SystemRandom::new(),
            signing_input.as_bytes(),
            &mut sig,
        )
        .map_err(|_| fail())?;
        Ok(format!("{signing_input}.{}", URL_SAFE_NO_PAD.encode(sig)))
    }
}

/// One Search Analytics row (dimensions `query`, `page`).
#[derive(Debug, Clone, PartialEq)]
pub struct AnalyticsRow {
    /// Search query.
    pub query: String,
    /// Result URL.
    pub page: String,
    /// Clicks.
    pub clicks: i64,
    /// Impressions.
    pub impressions: i64,
    /// Average position (1 = first result).
    pub position: f64,
}

/// A property the account can read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    /// `sc-domain:example.com` or `https://www.example.com/`.
    pub url: String,
    /// `siteOwner`, `siteFullUser`, `siteRestrictedUser` or
    /// `siteUnverifiedUser`.
    pub permission: String,
}

/// Search Console HTTP client.
#[derive(Debug, Clone)]
pub struct SearchConsoleClient {
    http: reqwest::Client,
    token_url: String,
    api_url: String,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
}

#[derive(Deserialize)]
struct SitesResponse {
    #[serde(default, rename = "siteEntry")]
    site_entry: Vec<SiteEntry>,
}

#[derive(Deserialize)]
struct SiteEntry {
    #[serde(rename = "siteUrl")]
    site_url: String,
    #[serde(default, rename = "permissionLevel")]
    permission_level: String,
}

#[derive(Deserialize)]
struct QueryResponse {
    #[serde(default)]
    rows: Vec<QueryRow>,
}

#[derive(Deserialize)]
struct QueryRow {
    #[serde(default)]
    keys: Vec<String>,
    #[serde(default)]
    clicks: f64,
    #[serde(default)]
    impressions: f64,
    #[serde(default)]
    position: f64,
}

impl SearchConsoleClient {
    /// Client for Google's endpoints.
    pub fn new() -> Result<Self, IntegrationError> {
        Self::with_endpoints(TOKEN_URL, API_URL)
    }

    /// Client for specific endpoints (tests).
    pub fn with_endpoints(
        token_url: impl Into<String>,
        api_url: impl Into<String>,
    ) -> Result<Self, IntegrationError> {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!(
                "HostingOS/",
                env!("CARGO_PKG_VERSION"),
                " (Search Console)"
            ))
            .build()
            .map_err(|e| IntegrationError::Transport(e.to_string()))?;
        Ok(Self {
            http,
            token_url: token_url.into(),
            api_url: api_url.into(),
        })
    }

    /// Exchanges a signed assertion for an access token (valid ~1 hour).
    pub async fn access_token(&self, account: &ServiceAccount) -> Result<String, IntegrationError> {
        if hos_core::net::is_offline() {
            return Err(IntegrationError::Config(
                "outgoing connections are disabled".into(),
            ));
        }
        // The audience is always Google's token endpoint, also in tests.
        let assertion = account.assertion(TOKEN_URL, chrono::Utc::now().timestamp())?;
        let res = self
            .http
            .post(&self.token_url)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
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
        let token: TokenResponse = res
            .json()
            .await
            .map_err(|e| IntegrationError::Transport(e.to_string()))?;
        Ok(token.access_token)
    }

    /// Properties the account has been added to.
    pub async fn sites(&self, token: &str) -> Result<Vec<Site>, IntegrationError> {
        let res = self
            .http
            .get(format!("{}/sites", self.api_url))
            .bearer_auth(token)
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
        let body: SitesResponse = res
            .json()
            .await
            .map_err(|e| IntegrationError::Transport(e.to_string()))?;
        Ok(body
            .site_entry
            .into_iter()
            .map(|s| Site {
                url: s.site_url,
                permission: s.permission_level,
            })
            .collect())
    }

    /// Every query × page row of one day for `site` (at most `max_rows`).
    pub async fn day(
        &self,
        token: &str,
        site: &str,
        day: NaiveDate,
        max_rows: usize,
    ) -> Result<Vec<AnalyticsRow>, IntegrationError> {
        let site_enc: String = url::form_urlencoded::byte_serialize(site.as_bytes()).collect();
        let endpoint = format!("{}/sites/{site_enc}/searchAnalytics/query", self.api_url);
        let mut out = Vec::new();
        while out.len() < max_rows {
            let res = self
                .http
                .post(&endpoint)
                .bearer_auth(token)
                .json(&json!({
                    "startDate": day.to_string(),
                    "endDate": day.to_string(),
                    "dimensions": ["query", "page"],
                    "type": "web",
                    "rowLimit": PAGE_SIZE.min(max_rows - out.len()),
                    "startRow": out.len(),
                }))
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
            let body: QueryResponse = res
                .json()
                .await
                .map_err(|e| IntegrationError::Transport(e.to_string()))?;
            let got = body.rows.len();
            out.extend(body.rows.into_iter().filter_map(|r| {
                let mut keys = r.keys.into_iter();
                Some(AnalyticsRow {
                    query: keys.next()?,
                    page: keys.next()?,
                    clicks: r.clicks.round() as i64,
                    impressions: r.impressions.round() as i64,
                    position: r.position,
                })
            }));
            if got < PAGE_SIZE {
                break;
            }
        }
        Ok(out)
    }
}

/// Maps an HTTP failure to an error with Google's message (shortened; never
/// contains the key or the token).
fn api_error(status: u16, body: &str) -> IntegrationError {
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("error_description"))
                .or_else(|| v.get("error"))
                .and_then(|m| m.as_str().map(str::to_owned))
        })
        .unwrap_or_default();
    let message: String = message.chars().take(300).collect();
    match status {
        400 | 401 => IntegrationError::Config(format!("Google rejected the key: {message}")),
        403 | 404 => IntegrationError::Config(format!(
            "the service account cannot read this property: {message}"
        )),
        _ => IntegrationError::Transport(format!("Google answered {status}: {message}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_bad_key_files() {
        assert!(ServiceAccount::parse("nope").is_err());
        assert!(ServiceAccount::parse(r#"{"type":"authorized_user"}"#).is_err());
        assert!(
            ServiceAccount::parse(
                r#"{"type":"service_account","client_email":"a@b.iam.gserviceaccount.com","private_key":"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----\n"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn errors_keep_googles_message() {
        let e = api_error(
            403,
            r#"{"error":{"code":403,"message":"User does not have sufficient permission"}}"#,
        );
        assert!(e.to_string().contains("sufficient permission"));
    }
}
