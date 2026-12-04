//! Google Search Console connection of a company (`traffic.gsc_*` settings)
//! and the daily import into `search_query_stats`.
//!
//! | Setting | Value |
//! |---|---|
//! | `traffic.gsc_site` | property, `sc-domain:example.com` or `https://www.example.com/` |
//! | `traffic.gsc_account` | e-mail address of the service account (shown in the admin) |
//! | `traffic.gsc_key` | the service-account key file, sealed with [`key_aad`], base64 |
//! | `traffic.gsc_state` | outcome of the last import: `{at, ok, message, days, rows}` |
//!
//! The key never leaves the server again once saved: the admin shows only
//! the account's e-mail address.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chrono::{Duration, NaiveDate, Utc};
use hos_core::ids::TenantId;
use hos_core::{CoreError, IntegrationError};
use hos_db::repo::platform;
use hos_db::repo::traffic::{self, QueryStat};
use hos_seo::search_console::{SearchConsoleClient, ServiceAccount, Site};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Billing, BillingResult};

/// Property setting.
pub const SITE_KEY: &str = "traffic.gsc_site";
/// Service-account e-mail setting.
pub const ACCOUNT_KEY: &str = "traffic.gsc_account";
/// Sealed key file setting.
pub const KEY_KEY: &str = "traffic.gsc_key";
/// Last import outcome setting.
pub const STATE_KEY: &str = "traffic.gsc_state";

/// Days imported on the first run.
const BACKFILL_DAYS: i64 = 90;
/// Days re-read on every run (Google revises the most recent days).
const REFRESH_DAYS: i64 = 4;
/// Rows kept per day.
const MAX_ROWS_PER_DAY: usize = 25_000;

/// AAD of the sealed key file.
pub fn key_aad(tenant_id: TenantId) -> Vec<u8> {
    let mut out = b"hos:search-console-key:".to_vec();
    out.extend_from_slice(tenant_id.as_uuid().as_bytes());
    out
}

/// Outcome of the last import (`traffic.gsc_state`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncState {
    /// When it ran (RFC 3339).
    #[serde(default)]
    pub at: String,
    /// Whether it succeeded.
    #[serde(default)]
    pub ok: bool,
    /// Error text of a failed run.
    #[serde(default)]
    pub message: String,
    /// Days read.
    #[serde(default)]
    pub days: i64,
    /// Rows stored.
    #[serde(default)]
    pub rows: i64,
}

/// What the admin shows about the connection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Connection {
    /// Property (empty = not connected).
    pub site: String,
    /// Service-account e-mail.
    pub account: String,
    /// Last import, if any.
    pub state: Option<SyncState>,
}

impl Connection {
    /// A key and a property are stored.
    pub fn connected(&self) -> bool {
        !self.site.is_empty() && !self.account.is_empty()
    }
}

fn text(v: Option<Value>) -> String {
    v.and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

/// Normalises a property: `sc-domain:host` or an `http(s)://…/` URL prefix.
pub fn normalize_site(input: &str) -> Option<String> {
    let s = input.trim();
    if let Some(host) = s.strip_prefix("sc-domain:") {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        let ok = !host.is_empty()
            && host.len() <= 253
            && host.contains('.')
            && host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
        return ok.then(|| format!("sc-domain:{host}"));
    }
    let url = url::Url::parse(s).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    let mut out = url.to_string();
    if !out.ends_with('/') {
        out.push('/');
    }
    (out.len() <= 300).then_some(out)
}

impl Billing {
    /// The stored connection (never the key).
    pub async fn search_console(&self, tenant_id: TenantId) -> BillingResult<Connection> {
        let mut map = platform::get_settings(self.pool(), tenant_id, "traffic.gsc_").await?;
        Ok(Connection {
            site: text(map.remove(SITE_KEY)),
            account: text(map.remove(ACCOUNT_KEY)),
            state: map
                .remove(STATE_KEY)
                .and_then(|v| serde_json::from_value(v).ok()),
        })
    }

    /// Checks `key_json` against Google and returns the properties the
    /// account can read. Nothing is stored.
    pub async fn search_console_sites(&self, key_json: &str) -> BillingResult<Vec<Site>> {
        let account = ServiceAccount::parse(key_json)?;
        let client = SearchConsoleClient::new()?;
        let token = client.access_token(&account).await?;
        Ok(client.sites(&token).await?)
    }

    /// Stores the connection after checking that the account can read
    /// `site`. `key_json` empty keeps the stored key (only the property
    /// changes).
    pub async fn connect_search_console(
        &self,
        tenant_id: TenantId,
        site: &str,
        key_json: &str,
    ) -> BillingResult<Connection> {
        let site = normalize_site(site).ok_or_else(|| {
            CoreError::Validation(
                "the property must look like sc-domain:example.com or https://www.example.com/"
                    .into(),
            )
        })?;
        let (account, new_key) = if key_json.trim().is_empty() {
            (self.search_console_account(tenant_id).await?, false)
        } else {
            (ServiceAccount::parse(key_json)?, true)
        };
        let client = SearchConsoleClient::new()?;
        let token = client.access_token(&account).await?;
        let sites = client.sites(&token).await?;
        if !sites
            .iter()
            .any(|s| s.url == site && s.permission != "siteUnverifiedUser")
        {
            return Err(IntegrationError::Config(format!(
                "{} has not been added as a user of {site} in Search Console",
                account.client_email
            ))
            .into());
        }
        if new_key {
            let sealed = self
                .secret_box()
                .encrypt(key_json.trim().as_bytes(), &key_aad(tenant_id))?;
            platform::set_setting(
                self.pool(),
                tenant_id,
                KEY_KEY,
                &json!(STANDARD.encode(sealed)),
            )
            .await?;
            platform::set_setting(
                self.pool(),
                tenant_id,
                ACCOUNT_KEY,
                &json!(account.client_email),
            )
            .await?;
        }
        platform::set_setting(self.pool(), tenant_id, SITE_KEY, &json!(site)).await?;
        self.search_console(tenant_id).await
    }

    /// Removes the key, the property and the imported statistics.
    pub async fn disconnect_search_console(&self, tenant_id: TenantId) -> BillingResult<()> {
        for key in [SITE_KEY, ACCOUNT_KEY, KEY_KEY, STATE_KEY] {
            platform::delete_setting(self.pool(), tenant_id, key).await?;
        }
        traffic::delete_query_stats(self.pool(), tenant_id).await?;
        Ok(())
    }

    async fn search_console_account(&self, tenant_id: TenantId) -> BillingResult<ServiceAccount> {
        let sealed = text(platform::get_setting(self.pool(), tenant_id, KEY_KEY).await?);
        let not_connected =
            || CoreError::Validation("Search Console is not connected: upload a key file".into());
        if sealed.is_empty() {
            return Err(not_connected());
        }
        let bytes = STANDARD.decode(sealed).map_err(|_| not_connected())?;
        let plain = self.secret_box().decrypt(&bytes, &key_aad(tenant_id))?;
        let json = String::from_utf8(plain).map_err(|_| not_connected())?;
        Ok(ServiceAccount::parse(&json)?)
    }

    /// Imports the recent days from Search Console: the last
    /// [`BACKFILL_DAYS`] on the first run, afterwards from a few days before
    /// the newest stored day (Google revises recent days). A company without
    /// a connection is skipped. The outcome is stored in `traffic.gsc_state`
    /// and returned; a provider failure is recorded there and is not an
    /// error of the task.
    pub async fn sync_search_console(&self, tenant_id: TenantId) -> BillingResult<Value> {
        let conn = self.search_console(tenant_id).await?;
        if !conn.connected() {
            return Ok(json!({"connected": false}));
        }
        let outcome = self.import_search_console(tenant_id, &conn.site).await;
        let state = match &outcome {
            Ok((days, rows)) => SyncState {
                at: Utc::now().to_rfc3339(),
                ok: true,
                message: String::new(),
                days: *days,
                rows: *rows,
            },
            Err(e) => SyncState {
                at: Utc::now().to_rfc3339(),
                ok: false,
                message: e.to_string().chars().take(400).collect(),
                days: 0,
                rows: 0,
            },
        };
        platform::set_setting(self.pool(), tenant_id, STATE_KEY, &json!(state)).await?;
        if let Err(e) = &outcome {
            tracing::warn!(%tenant_id, error = %e, "Search Console import failed");
        }
        Ok(json!({"connected": true, "state": state}))
    }

    async fn import_search_console(
        &self,
        tenant_id: TenantId,
        site: &str,
    ) -> BillingResult<(i64, i64)> {
        let account = self.search_console_account(tenant_id).await?;
        let client = SearchConsoleClient::new()?;
        let token = client.access_token(&account).await?;
        // Search Console days are Pacific time and arrive two to three days
        // late; yesterday (UTC) is the newest day worth asking for.
        let last: NaiveDate = Utc::now().date_naive() - Duration::days(1);
        let first = match traffic::search_days(self.pool(), tenant_id).await? {
            Some((_, newest)) => (newest - Duration::days(REFRESH_DAYS - 1))
                .max(last - Duration::days(BACKFILL_DAYS - 1)),
            None => last - Duration::days(BACKFILL_DAYS - 1),
        };
        let (mut days, mut rows) = (0, 0);
        let mut day = first.min(last);
        while day <= last {
            let fetched = client.day(&token, site, day, MAX_ROWS_PER_DAY).await?;
            // An empty answer for a recent day means "not published yet":
            // keep what is stored.
            if !fetched.is_empty() {
                let stats: Vec<QueryStat> = fetched
                    .into_iter()
                    .map(|r| QueryStat {
                        query: r.query,
                        page: r.page,
                        clicks: i32::try_from(r.clicks).unwrap_or(i32::MAX),
                        impressions: i32::try_from(r.impressions).unwrap_or(i32::MAX),
                        position_sum: r.position * r.impressions as f64,
                    })
                    .collect();
                let written =
                    traffic::replace_query_stats(self.pool(), tenant_id, day, &stats).await?;
                rows += i64::try_from(written).unwrap_or(i64::MAX);
            }
            days += 1;
            day += Duration::days(1);
        }
        Ok((days, rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn properties() {
        assert_eq!(
            normalize_site(" sc-domain:Example.com ").as_deref(),
            Some("sc-domain:example.com")
        );
        assert_eq!(
            normalize_site("https://www.example.com").as_deref(),
            Some("https://www.example.com/")
        );
        assert_eq!(normalize_site("sc-domain:"), None);
        assert_eq!(normalize_site("ftp://example.com/"), None);
        assert_eq!(normalize_site("example.com"), None);
    }
}
