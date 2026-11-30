//! Exchange rates: the Central Bank of Türkiye source, scheduled and
//! on-demand checks, and re-pricing of everything that follows a rate.
//!
//! Prices are entered in the base currency only; an amount in another
//! currency is `round(base × rate × (1 + margin / 100))` (hos-core `fx`).
//! A currency's rate is either typed by staff (`manual`) or taken from the
//! TCMB daily bulletin (`tcmb`, "döviz satış" / `ForexSelling`). TCMB quotes
//! Turkish lira per foreign unit, so any pair is a cross rate through TRY.
//!
//! When a rate (or margin) changes, the stored amounts that follow it are
//! re-priced at once: open, unlocked invoices with base-priced lines
//! (`invoices::reprice_invoice`) and the client-currency recurring prices
//! of services, addons and domains (`fx::reprice_recurring`). Paid invoices
//! (and invoices whose e-invoice was issued) are locked and never change.
//!
//! A failed check never breaks anything: the last known rate stays, and the
//! failure is recorded on the currency (`rate_error`, shown to staff).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, Utc};
use hos_core::CoreError;
use hos_core::async_trait;
use hos_core::ids::TenantId;
use hos_core::money::Currency;
use hos_db::enums::RateSource as RateSourceKind;
use hos_db::repo::fx::{self as repo, CheckedRate, RateSettings};
use hos_db::repo::{catalog, invoices};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{Billing, BillingResult};

/// The TCMB daily bulletin (today's rates; on weekends and holidays the last
/// published bulletin).
pub const TCMB_URL: &str = "https://www.tcmb.gov.tr/kurlar/today.xml";

/// How old the last successful check may be when a client opens an invoice
/// or starts a payment before the rate is checked again.
pub const VIEW_MAX_AGE: Duration = Duration::from_secs(15 * 60);

/// How long an on-demand check (page view, payment start) may wait for the
/// source before the last known rate is used.
pub const VIEW_TIMEOUT: Duration = Duration::from_secs(3);

/// After a failed check, on-demand checks wait this long before trying again.
pub const ERROR_BACKOFF: Duration = Duration::from_secs(5 * 60);

// ---------------------------------------------------------------------------
// source
// ---------------------------------------------------------------------------

/// Rates of one bulletin: Turkish lira per one unit of each currency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bulletin {
    /// Bulletin date.
    pub date: Option<NaiveDate>,
    /// TRY per 1 unit (`ForexSelling / Unit`).
    pub try_per_unit: BTreeMap<Currency, Decimal>,
}

impl Bulletin {
    /// Lira per unit of `c` (1 for TRY).
    fn quote(&self, c: Currency) -> Option<Decimal> {
        if c == Currency::TRY {
            return Some(Decimal::ONE);
        }
        self.try_per_unit.get(&c).copied()
    }

    /// Value of one `base` unit in `target` (cross rate through TRY).
    pub fn rate(&self, base: Currency, target: Currency) -> Option<Decimal> {
        if base == target {
            return Some(Decimal::ONE);
        }
        hos_core::fx::cross_rate(self.quote(base)?, self.quote(target)?).ok()
    }
}

/// Where automatic rates come from (the TCMB bulletin in production; a
/// fixed table or a failure in tests — tests never use the network).
#[async_trait]
pub trait RateSource: Send + Sync + std::fmt::Debug + 'static {
    /// The current bulletin, or why it could not be fetched.
    async fn fetch(&self) -> Result<Bulletin, String>;
}

#[derive(Debug, Deserialize)]
struct XmlBulletin {
    #[serde(rename = "@Date", default)]
    date: Option<String>,
    #[serde(rename = "@Tarih", default)]
    tarih: Option<String>,
    #[serde(rename = "Currency", default)]
    currencies: Vec<XmlCurrency>,
}

#[derive(Debug, Deserialize)]
struct XmlCurrency {
    #[serde(rename = "@CurrencyCode", default)]
    code: Option<String>,
    #[serde(rename = "@Kod", default)]
    kod: Option<String>,
    #[serde(rename = "Unit", default)]
    unit: Option<String>,
    #[serde(rename = "ForexSelling", default)]
    forex_selling: Option<String>,
}

/// Parses the TCMB bulletin (`today.xml`): every `Currency` element with a
/// `CurrencyCode` (or `Kod`), a `Unit` and a non-empty `ForexSelling`
/// ("döviz satış") becomes `ForexSelling / Unit` lira per unit. Elements
/// without a selling rate (e.g. `XDR`) are skipped.
pub fn parse_tcmb(xml: &str) -> Result<Bulletin, String> {
    let doc: XmlBulletin =
        quick_xml::de::from_str(xml).map_err(|e| format!("invalid TCMB bulletin: {e}"))?;
    let date = doc
        .date
        .as_deref()
        .and_then(|d| NaiveDate::parse_from_str(d.trim(), "%m/%d/%Y").ok())
        .or_else(|| {
            doc.tarih
                .as_deref()
                .and_then(|d| NaiveDate::parse_from_str(d.trim(), "%d.%m.%Y").ok())
        });
    let mut try_per_unit = BTreeMap::new();
    for c in doc.currencies {
        let Some(code) = c
            .code
            .as_deref()
            .or(c.kod.as_deref())
            .and_then(|s| Currency::new(s).ok())
        else {
            continue;
        };
        let selling = c
            .forex_selling
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<Decimal>().ok());
        let unit = c
            .unit
            .as_deref()
            .map(str::trim)
            .and_then(|s| s.parse::<Decimal>().ok())
            .unwrap_or(Decimal::ONE);
        let (Some(selling), true) = (selling, unit > Decimal::ZERO) else {
            continue;
        };
        if selling <= Decimal::ZERO {
            continue;
        }
        try_per_unit.insert(code, selling / unit);
    }
    if try_per_unit.is_empty() {
        return Err("the TCMB bulletin has no selling rates".into());
    }
    Ok(Bulletin { date, try_per_unit })
}

/// The TCMB bulletin over HTTPS (public addresses only, short timeout; a
/// successful answer is reused for a few minutes).
#[derive(Debug)]
pub struct TcmbSource {
    url: String,
    timeout: Duration,
    cache: Mutex<Option<(Instant, Bulletin)>>,
}

impl TcmbSource {
    /// How long a fetched bulletin is reused.
    const CACHE: Duration = Duration::from_secs(5 * 60);

    /// The production source ([`TCMB_URL`]).
    pub fn new() -> Self {
        Self {
            url: TCMB_URL.to_owned(),
            timeout: Duration::from_secs(10),
            cache: Mutex::new(None),
        }
    }
}

impl Default for TcmbSource {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl RateSource for TcmbSource {
    async fn fetch(&self) -> Result<Bulletin, String> {
        if let Ok(guard) = self.cache.lock()
            && let Some((at, b)) = guard.as_ref()
            && at.elapsed() < Self::CACHE
        {
            return Ok(b.clone());
        }
        let client = hos_core::net::OutboundPolicy::Public
            .client_builder()
            .timeout(self.timeout)
            .user_agent("HostingOS exchange rates")
            .build()
            .map_err(|e| format!("HTTP client: {e}"))?;
        let resp = client
            .get(&self.url)
            .send()
            .await
            .map_err(|e| format!("TCMB request failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("TCMB answered HTTP {}", resp.status().as_u16()));
        }
        let body = hos_core::net::read_body_limited(resp, 1024 * 1024)
            .await
            .map_err(|e| format!("TCMB response: {e}"))?;
        let text = String::from_utf8_lossy(&body);
        let bulletin = parse_tcmb(&text)?;
        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some((Instant::now(), bulletin.clone()));
        }
        Ok(bulletin)
    }
}

/// A fixed bulletin (or failure) — for tests and offline installations.
#[derive(Debug)]
pub struct StaticRates {
    current: Mutex<Result<Bulletin, String>>,
}

impl StaticRates {
    /// Always fails with `reason` (no network).
    pub fn failing(reason: &str) -> Self {
        Self {
            current: Mutex::new(Err(reason.to_owned())),
        }
    }

    /// Serves `rates` (lira per unit).
    pub fn new(rates: &[(Currency, Decimal)]) -> Self {
        let s = Self::failing("");
        s.set(rates);
        s
    }

    /// Serves `rates` from now on.
    pub fn set(&self, rates: &[(Currency, Decimal)]) {
        if let Ok(mut g) = self.current.lock() {
            *g = Ok(Bulletin {
                date: None,
                try_per_unit: rates.iter().copied().collect(),
            });
        }
    }

    /// Fails with `reason` from now on.
    pub fn fail(&self, reason: &str) {
        if let Ok(mut g) = self.current.lock() {
            *g = Err(reason.to_owned());
        }
    }
}

#[async_trait]
impl RateSource for StaticRates {
    async fn fetch(&self) -> Result<Bulletin, String> {
        self.current
            .lock()
            .map_err(|_| "rate source unavailable".to_owned())?
            .clone()
    }
}

/// Holder of the swappable source on [`Billing`].
#[derive(Debug)]
pub(crate) struct SourceSlot(RwLock<Arc<dyn RateSource>>);

impl SourceSlot {
    pub(crate) fn new(source: Arc<dyn RateSource>) -> Self {
        Self(RwLock::new(source))
    }

    pub(crate) fn get(&self) -> Arc<dyn RateSource> {
        match self.0.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    pub(crate) fn set(&self, source: Arc<dyn RateSource>) {
        match self.0.write() {
            Ok(mut g) => *g = source,
            Err(p) => *p.into_inner() = source,
        }
    }
}

// ---------------------------------------------------------------------------
// refresh
// ---------------------------------------------------------------------------

/// Outcome of a rate check.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RefreshReport {
    /// Automatic currencies checked.
    pub checked: usize,
    /// Currencies whose rate changed, with the new rate.
    pub changed: Vec<(Currency, Decimal)>,
    /// Invoices re-priced.
    pub invoices_repriced: usize,
    /// Recurring prices (services, addons, domains) re-priced.
    pub recurring_repriced: u64,
    /// Why the check failed (the last known rates were kept).
    pub error: Option<String>,
    /// Bulletin date of the source.
    pub bulletin_date: Option<NaiveDate>,
}

impl Billing {
    /// The current rate source.
    pub fn rate_source(&self) -> Arc<dyn RateSource> {
        self.rates_slot().get()
    }

    /// Replaces the rate source (tests use [`StaticRates`]).
    pub fn set_rate_source(&self, source: Arc<dyn RateSource>) {
        self.rates_slot().set(source);
    }

    /// Checks the automatic (TCMB) currencies now: the scheduled
    /// `exchange_rates` task and the staff "update now" button. A failure is
    /// recorded on the currencies and returned in the report; it is not an
    /// error.
    pub async fn refresh_rates(&self, tenant_id: TenantId) -> BillingResult<RefreshReport> {
        self.refresh_rates_within(tenant_id, None).await
    }

    /// Refreshes the automatic rates when the last successful check is older
    /// than `max_age` (and the last failure older than [`ERROR_BACKOFF`]),
    /// waiting at most [`VIEW_TIMEOUT`] for the source. Used when a client
    /// opens invoices or starts a payment, so the amount shown and the
    /// amount charged agree. Never fails: problems are logged and the last
    /// known rate stays.
    pub async fn refresh_rates_if_stale(
        &self,
        tenant_id: TenantId,
        max_age: Duration,
    ) -> Option<RefreshReport> {
        let status = match repo::auto_rate_status(self.pool(), tenant_id).await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(%tenant_id, error = %e, "exchange rate status unavailable");
                return None;
            }
        };
        if status.count == 0 {
            return None;
        }
        let now = self.clock().now();
        let age = |t: DateTime<Utc>| (now - t).to_std().unwrap_or_default();
        if status.oldest_check.is_some_and(|t| age(t) < max_age) {
            return None;
        }
        if status.last_error_at.is_some_and(|t| age(t) < ERROR_BACKOFF) {
            return None;
        }
        match self
            .refresh_rates_within(tenant_id, Some(VIEW_TIMEOUT))
            .await
        {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!(%tenant_id, error = %e, "exchange rate refresh failed");
                None
            }
        }
    }

    async fn refresh_rates_within(
        &self,
        tenant_id: TenantId,
        timeout: Option<Duration>,
    ) -> BillingResult<RefreshReport> {
        let mut report = RefreshReport::default();
        let rows = catalog::list_currencies(self.pool(), tenant_id, false).await?;
        let auto: Vec<Currency> = rows
            .iter()
            .filter(|c| !c.is_default && c.rate_source == RateSourceKind::Tcmb)
            .map(|c| c.code)
            .collect();
        if auto.is_empty() {
            return Ok(report);
        }
        let base = repo::base_currency(self.pool(), tenant_id).await?;
        let now = self.clock().now();
        let source = self.rate_source();
        let fetched = match timeout {
            Some(t) => match tokio::time::timeout(t, source.fetch()).await {
                Ok(r) => r,
                Err(_) => Err(format!("no answer within {} s", t.as_secs())),
            },
            None => source.fetch().await,
        };
        let bulletin = match fetched {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(%tenant_id, error = %e, "exchange rate check failed; keeping the last rates");
                repo::record_rate_error(self.pool(), tenant_id, &auto, &e, now).await?;
                report.error = Some(e);
                return Ok(report);
            }
        };
        report.bulletin_date = bulletin.date;
        let mut missing = Vec::new();
        for code in &auto {
            report.checked += 1;
            let Some(rate) = bulletin.rate(base, *code) else {
                missing.push(*code);
                continue;
            };
            let changed = repo::record_rate(
                self.pool(),
                tenant_id,
                &CheckedRate {
                    code: *code,
                    rate,
                    checked_at: now,
                },
            )
            .await?;
            if changed {
                report.changed.push((*code, rate));
                let (inv, rec) = self.apply_rate(tenant_id, *code).await?;
                report.invoices_repriced += inv;
                report.recurring_repriced += rec;
            }
        }
        if !missing.is_empty() {
            let msg = format!(
                "the TCMB bulletin has no rate for {} against {base}",
                missing
                    .iter()
                    .map(Currency::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            repo::record_rate_error(self.pool(), tenant_id, &missing, &msg, now).await?;
            report.error = Some(msg);
        }
        Ok(report)
    }

    /// Re-prices what follows the rate of `code` (floating invoices,
    /// recurring prices) at its current rate and margin. Returns `(invoices,
    /// recurring prices)` changed.
    pub async fn apply_rate(
        &self,
        tenant_id: TenantId,
        code: Currency,
    ) -> BillingResult<(usize, u64)> {
        let mut conn = self.pool().acquire().await?;
        let Some(fx) = repo::rate_opt(&mut *conn, tenant_id, code).await? else {
            return Ok((0, 0));
        };
        if fx.is_identity() {
            return Ok((0, 0));
        }
        let mut repriced = 0;
        for id in invoices::floating_invoices(&mut *conn, tenant_id, code, fx.factor).await? {
            if invoices::reprice_invoice(&mut conn, tenant_id, id, &fx)
                .await?
                .is_some()
            {
                repriced += 1;
            }
        }
        // Services with configurable options convert part by part (the
        // product and each option), like their first charge.
        let mut option_prices =
            crate::pricing::ServiceOptionPrices::load(&mut conn, tenant_id).await?;
        let mut service_options = std::collections::HashMap::new();
        for (id, product, cycle, quantity, selections) in
            repo::services_with_options(&mut *conn, tenant_id, code).await?
        {
            let amounts = option_prices
                .amounts(&mut conn, tenant_id, product, cycle, quantity, &selections)
                .await?;
            service_options.insert(id, amounts);
        }
        let recurring =
            repo::reprice_recurring(&mut conn, tenant_id, &fx, &service_options).await?;
        if repriced > 0 || recurring > 0 {
            tracing::info!(%tenant_id, currency = %code, factor = %fx.factor, invoices = repriced,
                recurring, "re-priced at the new exchange rate");
        }
        Ok((repriced, recurring))
    }

    /// A service's renewal price `base` (base currency) in `fx.target`,
    /// converted like its first charge and its renewal invoices: the product
    /// and each selected option on their own
    /// ([`hos_core::fx::FxRate::convert_with_options`]).
    pub async fn convert_service_price(
        &self,
        tenant_id: TenantId,
        svc: &hos_db::repo::services::ServiceRow,
        base: Decimal,
        fx: &hos_core::fx::FxRate,
    ) -> BillingResult<Decimal> {
        if fx.is_identity() {
            return Ok(base);
        }
        let mut conn = self.pool().acquire().await?;
        let options = crate::pricing::ServiceOptionPrices::load(&mut conn, tenant_id)
            .await?
            .amounts(
                &mut conn,
                tenant_id,
                svc.product_id,
                svc.billing_cycle,
                svc.quantity,
                &svc.config_selections,
            )
            .await?;
        Ok(fx.convert_with_options(base, &options))
    }

    /// The rate the source publishes now for one base unit in `code` (a
    /// currency being added as automatic). `Err` with the reason when the
    /// source is unreachable or has no such rate.
    pub async fn source_rate(
        &self,
        tenant_id: TenantId,
        code: Currency,
    ) -> BillingResult<Result<Decimal, String>> {
        let base = repo::base_currency(self.pool(), tenant_id).await?;
        let fetched = match tokio::time::timeout(VIEW_TIMEOUT, self.rate_source().fetch()).await {
            Ok(r) => r,
            Err(_) => Err(format!("no answer within {} s", VIEW_TIMEOUT.as_secs())),
        };
        Ok(fetched.and_then(|b| {
            b.rate(base, code)
                .ok_or_else(|| format!("the TCMB bulletin has no rate for {code} against {base}"))
        }))
    }

    /// Saves the rate source / margin / manual rate of a currency and
    /// re-prices what follows it when its factor changed. A currency that
    /// just became automatic (or was never checked) is checked right away.
    pub async fn set_currency_rate(
        &self,
        tenant_id: TenantId,
        code: Currency,
        settings: &RateSettings,
    ) -> BillingResult<bool> {
        let before = catalog::get_currency(self.pool(), tenant_id, code)
            .await?
            .ok_or_else(|| CoreError::not_found("currency", code))?;
        if settings.source == RateSourceKind::Tcmb && !before.is_default {
            let base = repo::base_currency(self.pool(), tenant_id).await?;
            if !repo::tcmb_supported(code) || !repo::tcmb_supported(base) {
                return Err(CoreError::validation(format!(
                    "the central bank publishes no rate for {code} against {base}"
                )));
            }
        }
        let mut conn = self.pool().acquire().await?;
        let changed = repo::set_rate_settings(&mut conn, tenant_id, code, settings).await?;
        drop(conn);
        if changed {
            self.apply_rate(tenant_id, code).await?;
        }
        if settings.source == RateSourceKind::Tcmb
            && !before.is_default
            && (before.rate_source != RateSourceKind::Tcmb || before.rate_checked_at.is_none())
        {
            self.refresh_rates_within(tenant_id, Some(VIEW_TIMEOUT))
                .await?;
        }
        Ok(changed)
    }

    /// Switches the base currency of a company without financial history
    /// (`hostingos currency set-base`): see `hos_db::repo::fx::switch_base_currency`.
    /// Re-checks the automatic rates afterwards when applied.
    pub async fn switch_base_currency(
        &self,
        tenant_id: TenantId,
        to: Currency,
        apply: bool,
    ) -> BillingResult<repo::BaseSwitchReport> {
        let mut conn = self.pool().acquire().await?;
        let report = repo::switch_base_currency(&mut conn, tenant_id, to, apply).await?;
        drop(conn);
        if report.applied
            && let Err(e) = self
                .refresh_rates_within(tenant_id, Some(VIEW_TIMEOUT))
                .await
        {
            tracing::warn!(%tenant_id, error = %e, "rate check after the base switch failed");
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    /// The real bulletin of 27 November 2026 as published at
    /// https://www.tcmb.gov.tr/kurlar/today.xml (saved unchanged).
    const SAMPLE: &str = include_str!("../tests/fixtures/tcmb_today.xml");

    #[test]
    fn parses_the_real_bulletin() {
        let b = parse_tcmb(SAMPLE).expect("parse");
        assert_eq!(b.date, NaiveDate::from_ymd_opt(2026, 11, 27));
        assert_eq!(b.try_per_unit.get(&Currency::USD), Some(&dec!(50.6955)));
        assert_eq!(b.try_per_unit.get(&Currency::EUR), Some(&dec!(55.6058)));
        assert_eq!(b.try_per_unit.get(&Currency::GBP), Some(&dec!(66.6556)));
        // JPY is quoted per 100 units.
        let jpy = Currency::new("JPY").unwrap();
        assert_eq!(b.try_per_unit.get(&jpy), Some(&dec!(0.318744)));
        // Rates without a selling price (SDR) are skipped.
        assert!(!b.try_per_unit.contains_key(&Currency::new("XDR").unwrap()));
        assert_eq!(b.try_per_unit.len(), 21);
        // Every published code is one the migration and the seed treat as automatic.
        for code in b.try_per_unit.keys() {
            assert!(hos_db::repo::fx::tcmb_supported(*code), "{code}");
        }
    }

    #[test]
    fn cross_rates_through_the_lira() {
        let b = parse_tcmb(SAMPLE).unwrap();
        // USD base: 1 USD in TRY is the selling rate itself.
        assert_eq!(b.rate(Currency::USD, Currency::TRY), Some(dec!(50.6955)));
        // TRY base: 1 TRY in USD.
        assert_eq!(
            b.rate(Currency::TRY, Currency::USD),
            Some(dec!(0.0197256167))
        );
        // USD base: 1 USD in EUR.
        assert_eq!(
            b.rate(Currency::USD, Currency::EUR),
            Some(dec!(0.9116944635))
        );
        assert_eq!(b.rate(Currency::EUR, Currency::EUR), Some(Decimal::ONE));
        // Not published.
        assert_eq!(b.rate(Currency::USD, Currency::new("BRL").unwrap()), None);
    }

    #[test]
    fn malformed_bulletins_are_errors() {
        assert!(parse_tcmb("").is_err());
        assert!(parse_tcmb("<html><body>Bakım</body></html>").is_err());
        assert!(
            parse_tcmb(
                r#"<Tarih_Date Tarih="01.12.2026" Date="12/01/2026"><Currency CurrencyCode="USD"><Unit>1</Unit><ForexSelling/></Currency></Tarih_Date>"#
            )
            .is_err()
        );
        // Zero / negative / unparsable values are skipped, not trusted.
        let b = parse_tcmb(
            r#"<Tarih_Date Date="12/01/2026">
                 <Currency CurrencyCode="USD"><Unit>1</Unit><ForexSelling>0</ForexSelling></Currency>
                 <Currency CurrencyCode="EUR"><Unit>0</Unit><ForexSelling>50</ForexSelling></Currency>
                 <Currency CurrencyCode="GBP"><Unit>1</Unit><ForexSelling>abc</ForexSelling></Currency>
                 <Currency Kod="CHF"><Unit>1</Unit><ForexSelling> 60.5 </ForexSelling></Currency>
               </Tarih_Date>"#,
        )
        .unwrap();
        assert_eq!(b.try_per_unit.len(), 1);
        assert_eq!(
            b.try_per_unit.get(&Currency::new("CHF").unwrap()),
            Some(&dec!(60.5))
        );
    }
}
