//! Base currency and exchange rates (migration 0054).
//!
//! Every price is entered in the company's **base currency** (the default
//! currency, `currencies.is_default`; without currency rows
//! `tenants.default_currency`). Amounts in other currencies are derived with
//! [`FxRate`] (hos-core `fx`): the catalog readers convert base prices on
//! the fly, while stored amounts that must follow the rate (open invoices,
//! recurring prices of services, addons and domains) keep their base amount
//! next to them and are re-priced here when a rate changes.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use hos_core::CoreError;
use hos_core::fx::FxRate;
use hos_core::ids::{DomainId, ProductId, ServiceAddonId, ServiceId, TenantId};
use hos_core::money::{BillingCycle, Currency, Money};
use rust_decimal::Decimal;
use sqlx::{FromRow, PgConnection, PgExecutor};

use crate::enums::RateSource;
use crate::error::DbResult;

/// SQL expression of the base currency of the tenant bound as `$1`.
pub const BASE_CURRENCY_SQL: &str =
    "coalesce((select bc.code from currencies bc where bc.tenant_id = $1 and bc.is_default),
              (select bt.default_currency from tenants bt where bt.id = $1))";

/// The base currency of a company.
pub async fn base_currency(db: impl PgExecutor<'_>, tenant_id: TenantId) -> DbResult<Currency> {
    sqlx::query_scalar::<_, Currency>(&format!("select {BASE_CURRENCY_SQL}"))
        .bind(tenant_id)
        .fetch_optional(db)
        .await?
        .ok_or_else(|| CoreError::not_found("tenant", tenant_id))
}

#[derive(FromRow)]
struct RateRow {
    base: Option<Currency>,
    exchange_rate: Option<Decimal>,
    margin_percent: Option<Decimal>,
}

/// The conversion base → `target` with the current rate and margin; `None`
/// when `target` is neither the base currency nor a configured currency.
pub async fn rate_opt(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    target: Currency,
) -> DbResult<Option<FxRate>> {
    let row = sqlx::query_as::<_, RateRow>(
        "select coalesce((select code from currencies where tenant_id = $1 and is_default),
                         (select default_currency from tenants where id = $1)) as base,
                c.exchange_rate, c.margin_percent
           from (select 1) one
           left join currencies c on c.tenant_id = $1 and c.code = $2",
    )
    .bind(tenant_id)
    .bind(target)
    .fetch_one(db)
    .await?;
    let base = row
        .base
        .ok_or_else(|| CoreError::not_found("tenant", tenant_id))?;
    if base == target {
        return Ok(Some(FxRate::identity(base)));
    }
    match (row.exchange_rate, row.margin_percent) {
        (Some(rate), Some(margin)) => Ok(Some(FxRate::new(base, target, rate, margin)?)),
        _ => Ok(None),
    }
}

/// [`rate_opt`], refusing a currency the company does not have.
pub async fn rate(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    target: Currency,
) -> DbResult<FxRate> {
    rate_opt(db, tenant_id, target)
        .await?
        .ok_or_else(|| CoreError::validation(format!("{target} is not a currency of this company")))
}

/// Rate settings of a currency other than the base one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateSettings {
    pub source: RateSource,
    pub margin_percent: Decimal,
    /// The manual rate (ignored for [`RateSource::Tcmb`] unless the
    /// currency has no rate yet).
    pub manual_rate: Option<Decimal>,
}

/// Stores the rate source / margin (and the manual rate) of a currency.
/// The base currency keeps rate 1 and no margin. Returns whether the
/// effective factor changed.
pub async fn set_rate_settings(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    code: Currency,
    s: &RateSettings,
) -> DbResult<bool> {
    if s.margin_percent < Decimal::ZERO || s.margin_percent > Decimal::ONE_HUNDRED {
        return Err(CoreError::validation(
            "the margin must be between 0 and 100 %",
        ));
    }
    if s.manual_rate.is_some_and(|r| r <= Decimal::ZERO) {
        return Err(CoreError::validation("the exchange rate must be positive"));
    }
    let before = rate_opt(&mut *conn, tenant_id, code).await?;
    sqlx::query(
        "update currencies
            set rate_source = case when is_default then 'manual' else $3 end,
                margin_percent = case when is_default then 0 else $4 end,
                exchange_rate = case when is_default then 1
                                     when $5::numeric is not null and ($3 = 'manual' or exchange_rate is null)
                                     then $5 else exchange_rate end,
                rate_updated_at = case when not is_default and $5::numeric is not null and $3 = 'manual'
                                            and exchange_rate <> $5
                                       then now() else rate_updated_at end
          where tenant_id = $1 and code = $2",
    )
    .bind(tenant_id)
    .bind(code)
    .bind(s.source)
    .bind(s.margin_percent)
    .bind(s.manual_rate)
    .execute(&mut *conn)
    .await?;
    let after = rate_opt(&mut *conn, tenant_id, code).await?;
    Ok(before.map(|f| f.factor) != after.map(|f| f.factor))
}

/// Outcome of one rate check, for [`record_rate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckedRate {
    pub code: Currency,
    /// Value of one base unit in `code`.
    pub rate: Decimal,
    pub checked_at: DateTime<Utc>,
}

/// Stores a successfully checked rate of an automatic currency (clears the
/// last error). Returns `true` when the rate changed.
pub async fn record_rate(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    r: &CheckedRate,
) -> DbResult<bool> {
    let changed: Option<bool> = sqlx::query_scalar(
        "update currencies c
            set exchange_rate = $3,
                rate_updated_at = case when old.exchange_rate <> $3 then $4 else c.rate_updated_at end,
                rate_checked_at = $4, rate_error = null, rate_error_at = null
           from currencies old
          where c.tenant_id = $1 and c.code = $2 and not c.is_default
            and old.id = c.id
         returning old.exchange_rate <> $3",
    )
    .bind(tenant_id)
    .bind(r.code)
    .bind(r.rate)
    .bind(r.checked_at)
    .fetch_optional(db)
    .await?;
    Ok(changed.unwrap_or(false))
}

/// Records a failed check of the automatic currencies of a company; their
/// rates are kept.
pub async fn record_rate_error(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    codes: &[Currency],
    error: &str,
    at: DateTime<Utc>,
) -> DbResult<()> {
    let msg: String = error.chars().take(500).collect();
    sqlx::query(
        "update currencies set rate_error = $3, rate_error_at = $4
          where tenant_id = $1 and code = any($2) and not is_default",
    )
    .bind(tenant_id)
    .bind(codes)
    .bind(&msg)
    .bind(at)
    .execute(db)
    .await?;
    Ok(())
}

/// State of the automatic rates of a company.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoRateStatus {
    /// Automatic (`tcmb`) currencies.
    pub count: i64,
    /// Oldest successful check; `None` when one was never checked.
    pub oldest_check: Option<DateTime<Utc>>,
    /// Latest failed check still on record.
    pub last_error_at: Option<DateTime<Utc>>,
}

/// [`AutoRateStatus`] of a company.
pub async fn auto_rate_status(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
) -> DbResult<AutoRateStatus> {
    let row: (i64, i64, Option<DateTime<Utc>>, Option<DateTime<Utc>>) = sqlx::query_as(
        "select count(*), count(*) filter (where rate_checked_at is null),
                min(rate_checked_at), max(rate_error_at)
           from currencies
          where tenant_id = $1 and rate_source = 'tcmb' and not is_default",
    )
    .bind(tenant_id)
    .fetch_one(db)
    .await?;
    Ok(AutoRateStatus {
        count: row.0,
        oldest_check: if row.1 > 0 { None } else { row.2 },
        last_error_at: row.3,
    })
}

/// A service in `currency` whose renewal price follows the rate and that has
/// configurable options selected: `(id, product, cycle, quantity,
/// config_selections)`.
pub type ServiceWithOptions = (ServiceId, ProductId, BillingCycle, i32, crate::repo::Json);

/// The services in `currency` with a base renewal price and configurable
/// options ([`ServiceWithOptions`]): their price converts part by part.
pub async fn services_with_options(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    currency: Currency,
) -> DbResult<Vec<ServiceWithOptions>> {
    Ok(sqlx::query_as(
        "select id, product_id, billing_cycle, quantity, config_selections from services
          where tenant_id = $1 and currency = $2 and base_recurring_amount is not null
            and config_selections <> '{}'::jsonb",
    )
    .bind(tenant_id)
    .bind(currency)
    .fetch_all(db)
    .await?)
}

/// Updates the stored client-currency recurring prices of services, service
/// addons and domains in `fx.target` that have a base amount. Returns the
/// number of rows changed.
///
/// `service_options`: the base-currency amounts of the configurable options
/// of services ([`services_with_options`]): their renewal price converts
/// part by part ([`FxRate::convert_with_options`]), like their first charge
/// and their renewal invoices.
pub async fn reprice_recurring(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    fx: &FxRate,
    service_options: &HashMap<ServiceId, Vec<Decimal>>,
) -> DbResult<u64> {
    if fx.is_identity() {
        return Ok(0);
    }
    let cur = fx.target;
    let mut changed = 0;

    let services: Vec<(ServiceId, Decimal, Option<Decimal>)> = sqlx::query_as(
        "select id, base_recurring_amount, base_list_recurring_amount from services
          where tenant_id = $1 and currency = $2 and base_recurring_amount is not null",
    )
    .bind(tenant_id)
    .bind(cur)
    .fetch_all(&mut *conn)
    .await?;
    if !services.is_empty() {
        let options = |id: &ServiceId| service_options.get(id).map_or(&[][..], Vec::as_slice);
        let ids: Vec<ServiceId> = services.iter().map(|s| s.0).collect();
        let amounts: Vec<Decimal> = services
            .iter()
            .map(|s| fx.convert_with_options(s.1, options(&s.0)))
            .collect();
        let lists: Vec<Option<Decimal>> = services
            .iter()
            .map(|s| s.2.map(|l| fx.convert_with_options(l, options(&s.0))))
            .collect();
        changed += sqlx::query(
            "update services s set recurring_amount = u.amount,
                    list_recurring_amount = coalesce(u.list, s.list_recurring_amount)
               from unnest($2::uuid[], $3::numeric[], $4::numeric[]) as u(id, amount, list)
              where s.tenant_id = $1 and s.id = u.id
                and (s.recurring_amount <> u.amount or s.list_recurring_amount is distinct from coalesce(u.list, s.list_recurring_amount))",
        )
        .bind(tenant_id)
        .bind(&ids)
        .bind(&amounts)
        .bind(&lists)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }

    let addons: Vec<(ServiceAddonId, Decimal)> = sqlx::query_as(
        "select id, base_recurring_amount from service_addons
          where tenant_id = $1 and currency = $2 and base_recurring_amount is not null",
    )
    .bind(tenant_id)
    .bind(cur)
    .fetch_all(&mut *conn)
    .await?;
    if !addons.is_empty() {
        let ids: Vec<ServiceAddonId> = addons.iter().map(|a| a.0).collect();
        let amounts: Vec<Decimal> = addons.iter().map(|a| fx.convert(a.1)).collect();
        changed += sqlx::query(
            "update service_addons a set recurring_amount = u.amount
               from unnest($2::uuid[], $3::numeric[]) as u(id, amount)
              where a.tenant_id = $1 and a.id = u.id and a.recurring_amount <> u.amount",
        )
        .bind(tenant_id)
        .bind(&ids)
        .bind(&amounts)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }

    let domains: Vec<(DomainId, Decimal)> = sqlx::query_as(
        "select id, base_recurring_amount from domains
          where tenant_id = $1 and currency = $2 and base_recurring_amount is not null",
    )
    .bind(tenant_id)
    .bind(cur)
    .fetch_all(&mut *conn)
    .await?;
    if !domains.is_empty() {
        let ids: Vec<DomainId> = domains.iter().map(|d| d.0).collect();
        let amounts: Vec<Decimal> = domains.iter().map(|d| fx.convert(d.1)).collect();
        changed += sqlx::query(
            "update domains d set recurring_amount = u.amount
               from unnest($2::uuid[], $3::numeric[]) as u(id, amount)
              where d.tenant_id = $1 and d.id = u.id and d.recurring_amount <> u.amount",
        )
        .bind(tenant_id)
        .bind(&ids)
        .bind(&amounts)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    Ok(changed)
}

/// Stores the base-currency renewal price of a service (and of its list
/// price while a limited promotion runs).
pub async fn set_service_base(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: ServiceId,
    base: Option<Decimal>,
    base_list: Option<Decimal>,
) -> DbResult<()> {
    sqlx::query(
        "update services set base_recurring_amount = $3, base_list_recurring_amount = $4
          where tenant_id = $1 and id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(base)
    .bind(base_list)
    .execute(db)
    .await?;
    Ok(())
}

/// Stores the base-currency renewal price of a service addon.
pub async fn set_service_addon_base(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: ServiceAddonId,
    base: Option<Decimal>,
) -> DbResult<()> {
    sqlx::query(
        "update service_addons set base_recurring_amount = $3 where tenant_id = $1 and id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(base)
    .execute(db)
    .await?;
    Ok(())
}

/// Stores the base-currency renewal price (per year) of a domain.
pub async fn set_domain_base(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: DomainId,
    base: Option<Decimal>,
) -> DbResult<()> {
    sqlx::query("update domains set base_recurring_amount = $3 where tenant_id = $1 and id = $2")
        .bind(tenant_id)
        .bind(id)
        .bind(base)
        .execute(db)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// switching the base currency
// ---------------------------------------------------------------------------

/// Codes the Central Bank of Türkiye publishes a "döviz satış" rate for, plus
/// the lira itself (the quote currency): any pair of them has a rate.
pub const TCMB_CODES: [&str; 22] = [
    "TRY", "USD", "AUD", "DKK", "EUR", "GBP", "CHF", "SEK", "CAD", "KWD", "NOK", "SAR", "JPY",
    "RON", "RUB", "CNY", "PKR", "QAR", "KRW", "AZN", "AED", "KZT",
];

/// Whether the central bank publishes a rate for `code` (or it is TRY).
pub fn tcmb_supported(code: Currency) -> bool {
    TCMB_CODES.contains(&code.as_str())
}

/// What [`switch_base_currency`] did (or would do, or why it refused).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseSwitchReport {
    pub from: Currency,
    pub to: Currency,
    /// Financial records that block the switch: `(what, count)`.
    pub blockers: Vec<(&'static str, i64)>,
    /// Price rows taken over from the prices entered earlier in `to`.
    pub prices_kept: u64,
    /// Price rows converted from the old base currency with the rate.
    pub prices_converted: u64,
    /// Coupons whose fixed amount / minimum order was converted.
    pub coupons_converted: u64,
    /// New rates (one `to` unit in each other currency).
    pub rates: Vec<(Currency, Decimal)>,
    /// Settings holding amounts in the base currency: review them.
    pub money_settings: Vec<(String, serde_json::Value)>,
    /// The change was committed (`false`: dry run or refused).
    pub applied: bool,
}

#[derive(Debug, Clone, FromRow)]
struct PriceRec {
    item_id: uuid::Uuid,
    billing_cycle: Option<String>,
    action: Option<String>,
    years: Option<i16>,
    price: Decimal,
    setup_fee: Decimal,
    is_enabled: bool,
}

impl PriceRec {
    fn key(&self) -> (uuid::Uuid, Option<String>, Option<String>, Option<i16>) {
        (
            self.item_id,
            self.billing_cycle.clone(),
            self.action.clone(),
            self.years,
        )
    }
}

struct PriceTable {
    kind: &'static str,
    table: &'static str,
    owner: &'static str,
    items: &'static str,
    tld: bool,
    enabled: bool,
}

const PRICE_TABLES: [PriceTable; 4] = [
    PriceTable {
        kind: "product",
        table: "product_pricing",
        owner: "product_id",
        items: "products",
        tld: false,
        enabled: true,
    },
    PriceTable {
        kind: "addon",
        table: "product_addon_pricing",
        owner: "addon_id",
        items: "product_addons",
        tld: false,
        enabled: false,
    },
    PriceTable {
        kind: "option_value",
        table: "config_option_pricing",
        owner: "value_id",
        items: "config_option_values",
        tld: false,
        enabled: false,
    },
    PriceTable {
        kind: "tld",
        table: "tld_pricing",
        owner: "tld_id",
        items: "tlds",
        tld: true,
        enabled: false,
    },
];

impl PriceTable {
    fn select(&self) -> String {
        let (cycle, action, years, setup) = if self.tld {
            ("null::text", "action", "years", "0::numeric")
        } else {
            ("billing_cycle", "null::text", "null::int2", "setup_fee")
        };
        let enabled = if self.enabled { "is_enabled" } else { "true" };
        format!(
            "select {owner} as item_id, {cycle} as billing_cycle, {action} as action, {years} as years,
                    price, {setup} as setup_fee, {enabled} as is_enabled
               from {table} where tenant_id = $1 and currency = $2",
            owner = self.owner,
            table = self.table,
        )
    }
}

/// Settings that hold amounts in the base currency.
const MONEY_SETTINGS: [&str; 7] = [
    "billing.late_fee",
    "billing.add_funds_min",
    "billing.add_funds_max",
    "billing.credit_balance_max",
    "affiliates.commission_value",
    "affiliates.min_payout",
    "domains.price_margin",
];

/// Makes `to` the base currency of a company that has **no financial
/// history yet** (no invoices, payments, credit, orders, services, domains
/// or quotes; otherwise it refuses and lists them in `blockers`):
///
/// * prices: for every product / addon / option value / TLD price the price
///   entered earlier in `to` (kept in `currency_price_archive` by migration
///   0054) is used where one exists, otherwise the old base price is
///   converted with the current rate and margin of `to`. The old base prices
///   are archived in turn, so switching back finds them again;
/// * rates: every rate is rebased on `to` (`to` gets 1, the old base gets
///   `1 / rate`); automatic (TCMB) sources stay automatic when the central
///   bank publishes both currencies;
/// * coupons: fixed amounts in the old base currency and minimum order
///   amounts are converted.
///
/// With `apply = false` everything runs inside a transaction that is rolled
/// back (a dry run with exact counts). Amount settings (late fee, add-funds
/// limits, affiliate amounts, domain margin) are listed for review, not
/// converted. `tenants.default_currency` (the storefront display default and
/// the currency of new clients) is left as it is.
pub async fn switch_base_currency(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    to: Currency,
    apply: bool,
) -> DbResult<BaseSwitchReport> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let rows = sqlx::query_as::<_, crate::repo::catalog::CurrencyRow>(
        "select * from currencies where tenant_id = $1 order by code for update",
    )
    .bind(tenant_id)
    .fetch_all(&mut *tx)
    .await?;
    let from = base_currency(&mut *tx, tenant_id).await?;
    if from == to {
        return Err(CoreError::validation(format!(
            "{to} is already the base currency"
        )));
    }
    let target = rows
        .iter()
        .find(|c| c.code == to)
        .ok_or_else(|| CoreError::validation(format!("add {to} as a currency first")))?;
    if !target.is_active {
        return Err(CoreError::validation(format!("{to} is not active")));
    }
    if !rows.iter().any(|c| c.code == from) {
        return Err(CoreError::validation(format!(
            "the base currency {from} has no currency row"
        )));
    }
    let to_fx = FxRate::new(from, to, target.exchange_rate, target.margin_percent)?;
    let mut report = BaseSwitchReport {
        from,
        to,
        blockers: Vec::new(),
        prices_kept: 0,
        prices_converted: 0,
        coupons_converted: 0,
        rates: Vec::new(),
        money_settings: Vec::new(),
        applied: false,
    };

    let counts: (i64, i64, i64, i64, i64, i64, i64) = sqlx::query_as(
        "select (select count(*) from invoices where tenant_id = $1),
                (select count(*) from transactions where tenant_id = $1),
                (select count(*) from credits where tenant_id = $1),
                (select count(*) from orders where tenant_id = $1),
                (select count(*) from services where tenant_id = $1),
                (select count(*) from domains where tenant_id = $1),
                (select count(*) from quotes where tenant_id = $1)",
    )
    .bind(tenant_id)
    .fetch_one(&mut *tx)
    .await?;
    for (what, n) in [
        ("invoices", counts.0),
        ("transactions", counts.1),
        ("credit entries", counts.2),
        ("orders", counts.3),
        ("services", counts.4),
        ("domains", counts.5),
        ("quotes", counts.6),
    ] {
        if n > 0 {
            report.blockers.push((what, n));
        }
    }
    report.money_settings = sqlx::query_as::<_, (String, serde_json::Value)>(
        "select key, value from tenant_settings where tenant_id = $1 and key = any($2) order by key",
    )
    .bind(tenant_id)
    .bind(&MONEY_SETTINGS[..])
    .fetch_all(&mut *tx)
    .await?;
    if !report.blockers.is_empty() {
        tx.rollback().await?;
        return Ok(report);
    }

    // ---- prices ------------------------------------------------------------
    for t in &PRICE_TABLES {
        let old: Vec<PriceRec> = sqlx::query_as(&t.select())
            .bind(tenant_id)
            .bind(from)
            .fetch_all(&mut *tx)
            .await?;
        // Prices entered earlier in `to`: archived ones of items that still
        // exist, and any row of `to` still in the table (preferred).
        let mut kept: Vec<PriceRec> = sqlx::query_as(&format!(
            "select a.item_id, a.billing_cycle, a.action, a.years, a.price, a.setup_fee, a.is_enabled
               from currency_price_archive a
              where a.tenant_id = $1 and a.kind = $3 and a.currency = $2
                and exists (select 1 from {items} i where i.tenant_id = $1 and i.id = a.item_id)
              order by a.archived_at",
            items = t.items
        ))
        .bind(tenant_id)
        .bind(to)
        .bind(t.kind)
        .fetch_all(&mut *tx)
        .await?;
        kept.extend(
            sqlx::query_as::<_, PriceRec>(&t.select())
                .bind(tenant_id)
                .bind(to)
                .fetch_all(&mut *tx)
                .await?,
        );
        let mut new: std::collections::BTreeMap<_, PriceRec> = std::collections::BTreeMap::new();
        for r in kept {
            new.insert(r.key(), r);
        }
        report.prices_kept += new.len() as u64;
        for r in &old {
            if let std::collections::btree_map::Entry::Vacant(slot) = new.entry(r.key()) {
                report.prices_converted += 1;
                slot.insert(PriceRec {
                    price: to_fx.convert(r.price),
                    setup_fee: to_fx.convert(r.setup_fee),
                    ..r.clone()
                });
            }
        }
        // Archive the old base prices (replacing an older archive of them).
        sqlx::query(
            "delete from currency_price_archive where tenant_id = $1 and kind = $2 and currency = any($3)",
        )
        .bind(tenant_id)
        .bind(t.kind)
        .bind(vec![from, to])
        .execute(&mut *tx)
        .await?;
        if !old.is_empty() {
            sqlx::query(
                "insert into currency_price_archive
                        (tenant_id, kind, item_id, currency, billing_cycle, action, years, price, setup_fee, is_enabled)
                 select $1, $2, u.item, $3, u.cycle, u.action, u.years, u.price, u.setup, u.enabled
                   from unnest($4::uuid[], $5::text[], $6::text[], $7::int2[], $8::numeric[], $9::numeric[], $10::bool[])
                        as u(item, cycle, action, years, price, setup, enabled)",
            )
            .bind(tenant_id)
            .bind(t.kind)
            .bind(from)
            .bind(old.iter().map(|r| r.item_id).collect::<Vec<_>>())
            .bind(old.iter().map(|r| r.billing_cycle.clone()).collect::<Vec<_>>())
            .bind(old.iter().map(|r| r.action.clone()).collect::<Vec<_>>())
            .bind(old.iter().map(|r| r.years).collect::<Vec<_>>())
            .bind(old.iter().map(|r| r.price).collect::<Vec<_>>())
            .bind(old.iter().map(|r| r.setup_fee).collect::<Vec<_>>())
            .bind(old.iter().map(|r| r.is_enabled).collect::<Vec<_>>())
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(&format!(
            "delete from {table} where tenant_id = $1 and currency = any($2)",
            table = t.table
        ))
        .bind(tenant_id)
        .bind(vec![from, to])
        .execute(&mut *tx)
        .await?;
        let new: Vec<PriceRec> = new.into_values().collect();
        if new.is_empty() {
            continue;
        }
        let items: Vec<uuid::Uuid> = new.iter().map(|r| r.item_id).collect();
        let prices: Vec<Decimal> = new.iter().map(|r| r.price).collect();
        if t.tld {
            sqlx::query(
                "insert into tld_pricing (id, tenant_id, tld_id, currency, action, years, price)
                 select hf_uuid_v7(), $1, u.item, $2, u.action, u.years, u.price
                   from unnest($3::uuid[], $4::text[], $5::int2[], $6::numeric[]) as u(item, action, years, price)",
            )
            .bind(tenant_id)
            .bind(to)
            .bind(&items)
            .bind(new.iter().map(|r| r.action.clone()).collect::<Vec<_>>())
            .bind(new.iter().map(|r| r.years).collect::<Vec<_>>())
            .bind(&prices)
            .execute(&mut *tx)
            .await?;
        } else {
            let (cols, vals) = if t.enabled {
                (", is_enabled", ", u.enabled")
            } else {
                ("", "")
            };
            sqlx::query(&format!(
                "insert into {table} (id, tenant_id, {owner}, currency, billing_cycle, price, setup_fee{cols})
                 select hf_uuid_v7(), $1, u.item, $2, u.cycle, u.price, u.setup{vals}
                   from unnest($3::uuid[], $4::text[], $5::numeric[], $6::numeric[], $7::bool[])
                        as u(item, cycle, price, setup, enabled)",
                table = t.table,
                owner = t.owner,
            ))
            .bind(tenant_id)
            .bind(to)
            .bind(&items)
            .bind(new.iter().map(|r| r.billing_cycle.clone()).collect::<Vec<_>>())
            .bind(&prices)
            .bind(new.iter().map(|r| r.setup_fee).collect::<Vec<_>>())
            .bind(new.iter().map(|r| r.is_enabled).collect::<Vec<_>>())
            .execute(&mut *tx)
            .await?;
        }
    }

    // ---- coupons -----------------------------------------------------------
    let coupons: Vec<(uuid::Uuid, Decimal, Option<Currency>, Option<Decimal>)> = sqlx::query_as(
        "select id, value, currency, min_order_amount from coupons
          where tenant_id = $1 and (currency = $2 or min_order_amount is not null)",
    )
    .bind(tenant_id)
    .bind(from)
    .fetch_all(&mut *tx)
    .await?;
    for (id, value, currency, min_order) in coupons {
        let (value, currency) = if currency == Some(from) {
            (to_fx.convert(value), Some(to))
        } else {
            (value, currency)
        };
        sqlx::query(
            "update coupons set value = $3, currency = $4, min_order_amount = $5
              where tenant_id = $1 and id = $2",
        )
        .bind(tenant_id)
        .bind(id)
        .bind(value)
        .bind(currency)
        .bind(to_fx.convert_opt(min_order))
        .execute(&mut *tx)
        .await?;
        report.coupons_converted += 1;
    }

    // ---- rates and the default flag ---------------------------------------
    let to_rate = target.exchange_rate;
    let both_tcmb = |c: Currency| tcmb_supported(c) && tcmb_supported(to);
    for c in &rows {
        if c.code == to {
            continue;
        }
        let rate = hos_core::fx::cross_rate(c.exchange_rate, to_rate)?;
        let source = if c.code == from {
            if both_tcmb(c.code) {
                RateSource::Tcmb
            } else {
                RateSource::Manual
            }
        } else if c.rate_source == RateSource::Tcmb && !both_tcmb(c.code) {
            RateSource::Manual
        } else {
            c.rate_source
        };
        sqlx::query(
            "update currencies set exchange_rate = $3, rate_source = $4, rate_updated_at = now(),
                    rate_checked_at = null, is_default = false
              where tenant_id = $1 and code = $2",
        )
        .bind(tenant_id)
        .bind(c.code)
        .bind(rate)
        .bind(source)
        .execute(&mut *tx)
        .await?;
        report.rates.push((c.code, rate));
    }
    sqlx::query(
        "update currencies set is_default = true, exchange_rate = 1, margin_percent = 0,
                rate_source = 'manual', rate_updated_at = now(), rate_checked_at = null,
                rate_error = null, rate_error_at = null
          where tenant_id = $1 and code = $2",
    )
    .bind(tenant_id)
    .bind(to)
    .execute(&mut *tx)
    .await?;

    if apply {
        tx.commit().await?;
        report.applied = true;
    } else {
        tx.rollback().await?;
    }
    Ok(report)
}

/// The base amount of a recurring price stored in `currency`: `base` when
/// known, else the amount itself when `currency` is the base currency.
/// `None` for an older price in another currency (fixed).
pub fn effective_base(
    base: Option<Decimal>,
    amount: Decimal,
    currency: Currency,
    base_currency: Currency,
) -> Option<Decimal> {
    base.or((currency == base_currency).then_some(amount))
}

/// `amount` rounded to `currency` (helper for callers holding raw sums).
pub fn round(amount: Decimal, currency: Currency) -> Decimal {
    Money::new(amount, currency).round().amount
}
