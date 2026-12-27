//! Invoices, invoice lines, tax breakdown and gap-free numbering.
//!
//! ## Numbering
//!
//! Draft invoices have no number. A number is assigned when the invoice is
//! issued ([`create_invoice`] with `issue = true`, or [`issue_invoice`]) by
//! [`allocate_invoice_number`], which locks the tenant's `invoice_sequences`
//! row with `FOR UPDATE` inside the same transaction that writes the invoice.
//! A rollback therefore also rolls the counter back: numbers are strictly
//! consecutive per tenant, without gaps, even under concurrency (concurrent
//! issuers queue on the row lock).
//!
//! ## Totals
//!
//! Line `amount`s are rounded to the currency's minor unit when written.
//! [`recalculate_invoice`] recomputes `subtotal`, `discount_total`, each tax
//! line (`invoice_tax_lines`: non-compound lines on the taxable base, compound
//! lines on base + preceding taxes) and `total = subtotal + tax_total`; see
//! [`compute_totals`].

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use hos_core::CoreError;
use hos_core::domain::InvoiceStatus;
use hos_core::fx::FxRate;
use hos_core::ids::{
    ClientId, DomainId, IntegrationId, InvoiceId, InvoiceItemId, OrderItemId, ServiceAddonId,
    ServiceId, TaxRuleId, TenantId,
};
use hos_core::money::{Currency, Money};
use rust_decimal::Decimal;
use sqlx::{Acquire, FromRow, PgConnection, PgExecutor, Postgres, QueryBuilder};

use super::Json;
use super::catalog::TaxRuleRow;
use super::fx;
use crate::enums::InvoiceItemType;
use crate::error::{DbResult, like_contains, not_found};
use crate::ids::{InvoiceSequenceId, InvoiceTaxLineId};
use crate::page::{Page, Paged, fetch_paged};

/// Statuses that still expect money.
pub const OPEN_STATUSES: [InvoiceStatus; 3] = [
    InvoiceStatus::Unpaid,
    InvoiceStatus::PaymentPending,
    InvoiceStatus::Collections,
];

/// `invoices` row.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct InvoiceRow {
    pub id: InvoiceId,
    pub tenant_id: TenantId,
    pub client_id: ClientId,
    pub number: Option<String>,
    pub seq: Option<i64>,
    pub status: InvoiceStatus,
    pub currency: Currency,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    pub paid_at: Option<DateTime<Utc>>,
    pub cancelled_at: Option<DateTime<Utc>>,
    pub refunded_at: Option<DateTime<Utc>>,
    pub subtotal: Decimal,
    pub discount_total: Decimal,
    pub tax_total: Decimal,
    pub total: Decimal,
    pub amount_paid: Decimal,
    pub credit_applied: Decimal,
    /// `total - amount_paid - credit_applied` (generated column).
    pub balance: Decimal,
    pub payment_integration_id: Option<IntegrationId>,
    pub billing_snapshot: Json,
    pub notes: Option<String>,
    pub admin_notes: Option<String>,
    pub reminder_count: i32,
    pub last_reminder_at: Option<DateTime<Utc>>,
    pub late_fee_applied_at: Option<DateTime<Utc>>,
    pub external_ref: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Base currency of the company when the invoice was created (null on
    /// invoices older than migration 0054).
    pub base_currency: Option<Currency>,
    /// Factor base → `currency` of the amounts (1 in the base currency).
    pub fx_rate: Option<Decimal>,
    /// When the rate was fixed (payment, e-invoice); `None`: lines with a
    /// base amount follow the current rate while the invoice is open.
    pub fx_locked_at: Option<DateTime<Utc>>,
}

/// Statuses in which lines priced in the base currency follow the rate.
pub const FLOATING_STATUSES: [InvoiceStatus; 4] = [
    InvoiceStatus::Draft,
    InvoiceStatus::Unpaid,
    InvoiceStatus::PaymentPending,
    InvoiceStatus::Collections,
];

impl InvoiceRow {
    /// Open and past due as of `today`.
    pub fn is_overdue(&self, today: NaiveDate) -> bool {
        self.status.is_overdue(self.due_date, today)
    }

    /// Whether the invoice is in another currency than the base one and its
    /// rate is not fixed yet: lines with a base amount follow the rate.
    pub fn fx_floating(&self) -> bool {
        self.fx_locked_at.is_none()
            && FLOATING_STATUSES.contains(&self.status)
            && self.base_currency.is_some_and(|b| b != self.currency)
    }

    /// The conversion the amounts were computed with, when known.
    pub fn fx(&self) -> Option<FxRate> {
        let base = self.base_currency?;
        FxRate::with_factor(base, self.currency, self.fx_rate?).ok()
    }

    /// Balance as [`Money`].
    pub fn balance_money(&self) -> Money {
        Money::new(self.balance, self.currency)
    }

    /// Total as [`Money`].
    pub fn total_money(&self) -> Money {
        Money::new(self.total, self.currency)
    }
}

/// `invoice_items` row.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct InvoiceItemRow {
    pub id: InvoiceItemId,
    pub tenant_id: TenantId,
    pub invoice_id: InvoiceId,
    pub item_type: InvoiceItemType,
    pub service_id: Option<ServiceId>,
    pub service_addon_id: Option<ServiceAddonId>,
    pub domain_id: Option<DomainId>,
    pub order_item_id: Option<OrderItemId>,
    pub description: String,
    pub quantity: Decimal,
    pub unit_price: Decimal,
    pub amount: Decimal,
    pub taxable: bool,
    pub period_start: Option<NaiveDate>,
    pub period_end: Option<NaiveDate>,
    pub sort_order: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Unit price in the base currency: `unit_price` is derived from it
    /// while the invoice's rate floats. `None`: typed in the invoice
    /// currency (fixed).
    pub base_unit_price: Option<Decimal>,
    /// Base-currency parts of `base_unit_price` converted one by one (a
    /// product and each of its configurable options): `unit_price` is the
    /// sum of the converted parts. `None`: converted as one amount.
    pub base_unit_parts: Option<Vec<Decimal>>,
}

/// `invoice_tax_lines` row.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct InvoiceTaxLineRow {
    pub id: InvoiceTaxLineId,
    pub tenant_id: TenantId,
    pub invoice_id: InvoiceId,
    pub tax_rule_id: Option<TaxRuleId>,
    pub name: String,
    pub rate: Decimal,
    pub is_compound: bool,
    pub sort_order: i32,
    pub taxable_amount: Decimal,
    pub tax_amount: Decimal,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// `invoice_sequences` row.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct InvoiceSequenceRow {
    pub id: InvoiceSequenceId,
    pub tenant_id: TenantId,
    pub prefix: String,
    pub next_value: i64,
    pub padding: i16,
    pub reset_yearly: bool,
    pub current_year: Option<i32>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One line of a new invoice. `amount = round(quantity × unit_price)`.
///
/// With `base_unit_price` the line is priced in the base currency: on an
/// invoice in another currency `unit_price` is ignored and derived from it
/// with the invoice's rate ([`create_invoice`], [`add_invoice_items`]), and
/// follows the rate until the invoice is locked.
#[derive(Debug, Clone)]
pub struct NewInvoiceItem {
    pub item_type: InvoiceItemType,
    pub service_id: Option<ServiceId>,
    pub service_addon_id: Option<ServiceAddonId>,
    pub domain_id: Option<DomainId>,
    pub order_item_id: Option<OrderItemId>,
    pub description: String,
    pub quantity: Decimal,
    pub unit_price: Decimal,
    pub taxable: bool,
    pub period_start: Option<NaiveDate>,
    pub period_end: Option<NaiveDate>,
    pub base_unit_price: Option<Decimal>,
    /// Parts of `base_unit_price` converted one by one (see
    /// [`InvoiceItemRow::base_unit_parts`]); they must add up to it.
    pub base_unit_parts: Option<Vec<Decimal>>,
}

impl NewInvoiceItem {
    /// A taxable manual line with quantity 1.
    pub fn manual(description: &str, amount: Decimal) -> Self {
        Self {
            item_type: InvoiceItemType::Manual,
            service_id: None,
            service_addon_id: None,
            domain_id: None,
            order_item_id: None,
            description: description.to_owned(),
            quantity: Decimal::ONE,
            unit_price: amount,
            taxable: true,
            period_start: None,
            period_end: None,
            base_unit_price: None,
            base_unit_parts: None,
        }
    }

    /// The same line priced in the base currency when `base` is known
    /// (`unit_price` is then derived from it on an invoice in another
    /// currency).
    #[must_use]
    pub fn with_base(mut self, base: Option<Decimal>) -> Self {
        self.base_unit_price = base;
        self.base_unit_parts = None;
        self
    }

    /// [`with_base`](Self::with_base), converted part by part
    /// ([`InvoiceItemRow::base_unit_parts`]): a renewal of a product with
    /// configurable options, like its first charge. Parts that are a single
    /// amount or do not add up to `base` are ignored.
    #[must_use]
    pub fn with_base_parts(mut self, base: Option<Decimal>, parts: Vec<Decimal>) -> Self {
        self.base_unit_price = base;
        self.base_unit_parts = base
            .filter(|b| parts.len() > 1 && parts.iter().sum::<Decimal>() == *b)
            .map(|_| parts);
        self
    }

    /// A taxable service renewal line for `[period_start, period_end]`.
    pub fn service(
        service_id: ServiceId,
        description: &str,
        amount: Decimal,
        period_start: NaiveDate,
        period_end: Option<NaiveDate>,
    ) -> Self {
        Self {
            item_type: InvoiceItemType::Service,
            service_id: Some(service_id),
            period_start: Some(period_start),
            period_end,
            ..Self::manual(description, amount)
        }
    }
}

/// A tax rate applied to an invoice (snapshot of a tax rule).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaxLineInput {
    pub tax_rule_id: Option<TaxRuleId>,
    pub name: String,
    /// Percent, e.g. `20` for KDV %20.
    pub rate: Decimal,
    pub is_compound: bool,
}

impl From<&TaxRuleRow> for TaxLineInput {
    fn from(r: &TaxRuleRow) -> Self {
        Self {
            tax_rule_id: Some(r.id),
            name: r.name.clone(),
            rate: r.rate,
            is_compound: r.is_compound,
        }
    }
}

/// Input of [`create_invoice`].
#[derive(Debug, Clone)]
pub struct NewInvoice {
    pub client_id: ClientId,
    pub currency: Currency,
    pub issue_date: NaiveDate,
    pub due_date: NaiveDate,
    /// `true`: issue now (status `unpaid`, number assigned); `false`: draft.
    pub issue: bool,
    pub payment_integration_id: Option<IntegrationId>,
    pub notes: Option<String>,
    /// Client name / address / tax ids at issue time.
    pub billing_snapshot: Json,
    pub items: Vec<NewInvoiceItem>,
    /// Tax rates in application order (empty for tax-exempt clients).
    pub taxes: Vec<TaxLineInput>,
}

// ---------------------------------------------------------------------------
// totals (pure)
// ---------------------------------------------------------------------------

/// A line as seen by [`compute_totals`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TotalsLine {
    pub amount: Decimal,
    pub taxable: bool,
    pub is_discount: bool,
}

/// A tax rate as seen by [`compute_totals`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TotalsTax {
    pub rate: Decimal,
    pub is_compound: bool,
}

/// Result of [`compute_totals`]; `taxes[i] = (taxable_amount, tax_amount)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvoiceTotals {
    pub subtotal: Decimal,
    pub discount_total: Decimal,
    pub tax_total: Decimal,
    pub total: Decimal,
    pub taxes: Vec<(Decimal, Decimal)>,
}

/// Computes invoice totals, rounding every tax amount half-away-from-zero to
/// the currency's minor unit (hos-core `Money::round`).
pub fn compute_totals(
    currency: Currency,
    lines: &[TotalsLine],
    taxes: &[TotalsTax],
) -> InvoiceTotals {
    let round = |d: Decimal| Money::new(d, currency).round().amount;
    let subtotal = round(lines.iter().map(|l| l.amount).sum());
    let discount_total = round(
        -lines
            .iter()
            .filter(|l| l.is_discount)
            .map(|l| l.amount)
            .sum::<Decimal>(),
    );
    let base = round(lines.iter().filter(|l| l.taxable).map(|l| l.amount).sum());
    let mut out = Vec::with_capacity(taxes.len());
    let mut tax_total = Decimal::ZERO;
    for t in taxes {
        let taxable = if t.is_compound {
            base + tax_total
        } else {
            base
        };
        let amount = round(taxable * t.rate / Decimal::ONE_HUNDRED);
        tax_total += amount;
        out.push((taxable, amount));
    }
    InvoiceTotals {
        subtotal,
        discount_total: discount_total.max(Decimal::ZERO),
        tax_total,
        total: subtotal + tax_total,
        taxes: out,
    }
}

/// Formats an invoice number: `<prefix>[<year>]<zero-padded value>`.
pub fn format_invoice_number(
    prefix: &str,
    year: Option<i32>,
    value: i64,
    padding: usize,
) -> String {
    match year {
        Some(y) => format!("{prefix}{y}{value:0>padding$}"),
        None => format!("{prefix}{value:0>padding$}"),
    }
}

// ---------------------------------------------------------------------------
// numbering
// ---------------------------------------------------------------------------

/// Allocates the next invoice number of the tenant. **Must run inside the
/// transaction that writes the invoice** (the sequence row stays locked until
/// commit; a rollback returns the number). Returns `(number, seq)`.
pub async fn allocate_invoice_number(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    issue_date: NaiveDate,
) -> DbResult<(String, i64)> {
    sqlx::query("insert into invoice_sequences (id, tenant_id) values ($1, $2) on conflict (tenant_id) do nothing")
        .bind(InvoiceSequenceId::new())
        .bind(tenant_id)
        .execute(&mut *conn)
        .await?;
    let seq = sqlx::query_as::<_, InvoiceSequenceRow>(
        "select * from invoice_sequences where tenant_id = $1 for update",
    )
    .bind(tenant_id)
    .fetch_one(&mut *conn)
    .await?;
    let year = issue_date.year();
    let value = if seq.reset_yearly && seq.current_year != Some(year) {
        1
    } else {
        seq.next_value
    };
    sqlx::query("update invoice_sequences set next_value = $2, current_year = $3 where id = $1")
        .bind(seq.id)
        .bind(value + 1)
        .bind(year)
        .execute(&mut *conn)
        .await?;
    let padding = usize::try_from(seq.padding).unwrap_or(6);
    let number = format_invoice_number(
        &seq.prefix,
        seq.reset_yearly.then_some(year),
        value,
        padding,
    );
    Ok((number, value))
}

/// Configures the tenant's numbering (prefix, padding, yearly reset and,
/// optionally, the next value — e.g. when migrating from WHMCS).
pub async fn configure_invoice_sequence(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    prefix: &str,
    padding: i16,
    reset_yearly: bool,
    next_value: Option<i64>,
) -> DbResult<InvoiceSequenceRow> {
    Ok(sqlx::query_as::<_, InvoiceSequenceRow>(
        "insert into invoice_sequences (id, tenant_id, prefix, padding, reset_yearly, next_value)
         values ($1, $2, $3, $4, $5, coalesce($6, 1))
         on conflict (tenant_id) do update
            set prefix = excluded.prefix, padding = excluded.padding, reset_yearly = excluded.reset_yearly,
                next_value = coalesce($6, invoice_sequences.next_value)
         returning *",
    )
    .bind(InvoiceSequenceId::new())
    .bind(tenant_id)
    .bind(prefix)
    .bind(padding)
    .bind(reset_yearly)
    .bind(next_value)
    .fetch_one(db)
    .await?)
}

// ---------------------------------------------------------------------------
// create / modify
// ---------------------------------------------------------------------------

/// How lines with a base amount are written on an invoice.
#[derive(Debug, Clone, Copy)]
enum BaseLines {
    /// The invoice is in the base currency: `unit_price` as given.
    Identity,
    /// Floating invoice: `unit_price = fx.convert(base)`, base kept.
    Floating(FxRate),
    /// Fixed invoice (locked, or older than the base currency): converted
    /// once with `fx`, base dropped.
    Fixed(FxRate),
    /// The invoice currency has no rate: lines with a base amount are refused.
    Unknown,
}

/// The unit price of a line in the invoice currency: its base parts
/// converted one by one and added up when it has them, else its base unit
/// price converted as one amount.
pub fn convert_unit(fx: &FxRate, base: Decimal, parts: Option<&[Decimal]>) -> Decimal {
    match parts.filter(|p| p.len() > 1 && p.iter().sum::<Decimal>() == base) {
        Some(parts) => fx.convert_parts(parts),
        None => fx.convert(base),
    }
}

/// A line as written: unit price, base unit price, base parts.
type PricedLine = (Decimal, Option<Decimal>, Option<Vec<Decimal>>);

impl BaseLines {
    /// `(unit_price, base_unit_price, base_unit_parts)` of a line.
    fn apply(self, it: &NewInvoiceItem) -> DbResult<PricedLine> {
        let Some(base) = it.base_unit_price else {
            return Ok((it.unit_price, None, None));
        };
        let parts = it
            .base_unit_parts
            .clone()
            .filter(|p| p.len() > 1 && p.iter().sum::<Decimal>() == base);
        match self {
            Self::Identity => Ok((base, None, None)),
            Self::Floating(fx) => {
                Ok((convert_unit(&fx, base, parts.as_deref()), Some(base), parts))
            }
            Self::Fixed(fx) => Ok((convert_unit(&fx, base, parts.as_deref()), None, None)),
            Self::Unknown => Err(CoreError::validation(
                "the invoice currency has no exchange rate: the line cannot be converted",
            )),
        }
    }
}

async fn insert_items(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    invoice_id: InvoiceId,
    currency: Currency,
    first_sort: i32,
    items: &[NewInvoiceItem],
    base_lines: BaseLines,
) -> DbResult<Vec<InvoiceItemRow>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let priced = items
        .iter()
        .map(|it| base_lines.apply(it))
        .collect::<DbResult<Vec<_>>>()?;
    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(
        "insert into invoice_items (id, tenant_id, invoice_id, item_type, service_id, service_addon_id, domain_id,
                                    order_item_id, description, quantity, unit_price, amount, taxable,
                                    period_start, period_end, sort_order, base_unit_price, base_unit_parts) ",
    );
    qb.push_values(
        items.iter().zip(priced).enumerate(),
        |mut b, (i, (it, (unit_price, base, parts)))| {
            let amount = Money::new(it.quantity * unit_price, currency)
                .round()
                .amount;
            b.push_bind(InvoiceItemId::new())
                .push_bind(tenant_id)
                .push_bind(invoice_id)
                .push_bind(it.item_type)
                .push_bind(it.service_id)
                .push_bind(it.service_addon_id)
                .push_bind(it.domain_id)
                .push_bind(it.order_item_id)
                .push_bind(it.description.clone())
                .push_bind(it.quantity)
                .push_bind(unit_price)
                .push_bind(amount)
                .push_bind(it.taxable)
                .push_bind(it.period_start)
                .push_bind(it.period_end)
                .push_bind(first_sort + i32::try_from(i).unwrap_or(i32::MAX))
                .push_bind(base)
                .push_bind(parts);
        },
    );
    qb.push(" returning *");
    Ok(qb
        .build_query_as::<InvoiceItemRow>()
        .fetch_all(&mut *conn)
        .await?)
}

async fn insert_tax_lines(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    invoice_id: InvoiceId,
    taxes: &[TaxLineInput],
) -> DbResult<()> {
    if taxes.is_empty() {
        return Ok(());
    }
    let mut qb: QueryBuilder<'_, Postgres> = QueryBuilder::new(
        "insert into invoice_tax_lines (id, tenant_id, invoice_id, tax_rule_id, name, rate, is_compound, sort_order) ",
    );
    qb.push_values(taxes.iter().enumerate(), |mut b, (i, t)| {
        b.push_bind(InvoiceTaxLineId::new())
            .push_bind(tenant_id)
            .push_bind(invoice_id)
            .push_bind(t.tax_rule_id)
            .push_bind(t.name.clone())
            .push_bind(t.rate)
            .push_bind(t.is_compound)
            .push_bind(i32::try_from(i).unwrap_or(i32::MAX));
    });
    qb.build().execute(&mut *conn).await?;
    Ok(())
}

/// Locks the invoice row; returns `(currency, status)`.
async fn lock_invoice(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<(Currency, InvoiceStatus)> {
    sqlx::query_as::<_, (Currency, InvoiceStatus)>(
        "select currency, status from invoices where tenant_id = $1 and id = $2 for update",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| not_found("invoice", id))
}

/// Recomputes totals of a locked invoice (no transaction handling).
async fn recalc_locked(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
    currency: Currency,
) -> DbResult<InvoiceRow> {
    let lines: Vec<(Decimal, bool, InvoiceItemType)> = sqlx::query_as(
        "select amount, taxable, item_type from invoice_items where tenant_id = $1 and invoice_id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;
    let taxes: Vec<(InvoiceTaxLineId, Decimal, bool)> = sqlx::query_as(
        "select id, rate, is_compound from invoice_tax_lines
         where tenant_id = $1 and invoice_id = $2 order by sort_order, id",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_all(&mut *conn)
    .await?;

    let totals = compute_totals(
        currency,
        &lines
            .iter()
            .map(|(amount, taxable, kind)| TotalsLine {
                amount: *amount,
                taxable: *taxable,
                is_discount: *kind == InvoiceItemType::Discount,
            })
            .collect::<Vec<_>>(),
        &taxes
            .iter()
            .map(|(_, rate, is_compound)| TotalsTax {
                rate: *rate,
                is_compound: *is_compound,
            })
            .collect::<Vec<_>>(),
    );

    if !taxes.is_empty() {
        let ids: Vec<InvoiceTaxLineId> = taxes.iter().map(|t| t.0).collect();
        let bases: Vec<Decimal> = totals.taxes.iter().map(|t| t.0).collect();
        let amounts: Vec<Decimal> = totals.taxes.iter().map(|t| t.1).collect();
        sqlx::query(
            "update invoice_tax_lines t set taxable_amount = u.base, tax_amount = u.amount
             from unnest($1::uuid[], $2::numeric[], $3::numeric[]) as u(id, base, amount)
             where t.id = u.id",
        )
        .bind(&ids)
        .bind(&bases)
        .bind(&amounts)
        .execute(&mut *conn)
        .await?;
    }

    Ok(sqlx::query_as::<_, InvoiceRow>(
        "update invoices set subtotal = $3, discount_total = $4, tax_total = $5, total = $6
         where tenant_id = $1 and id = $2 returning *",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(totals.subtotal)
    .bind(totals.discount_total)
    .bind(totals.tax_total)
    .bind(totals.total)
    .fetch_one(&mut *conn)
    .await?)
}

/// Creates an invoice with lines and tax lines and computes its totals, all in
/// one transaction. With `issue = true` the invoice is `unpaid` and numbered.
pub async fn create_invoice(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    new: &NewInvoice,
) -> DbResult<InvoiceRow> {
    if new.due_date < new.issue_date {
        return Err(CoreError::validation("due date is before the issue date"));
    }
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let (number, seq) = if new.issue {
        let (n, s) = allocate_invoice_number(&mut tx, tenant_id, new.issue_date).await?;
        (Some(n), Some(s))
    } else {
        (None, None)
    };
    let status = if new.issue {
        InvoiceStatus::Unpaid
    } else {
        InvoiceStatus::Draft
    };
    let id = InvoiceId::new();
    // The current rate base → invoice currency; lines with a base amount are
    // converted with it and follow it while the invoice floats.
    let base = fx::base_currency(&mut *tx, tenant_id).await?;
    let rate = fx::rate_opt(&mut *tx, tenant_id, new.currency).await?;
    let base_lines = match rate {
        Some(fx) if fx.is_identity() => BaseLines::Identity,
        Some(fx) => BaseLines::Floating(fx),
        None => BaseLines::Unknown,
    };
    sqlx::query(
        "insert into invoices (id, tenant_id, client_id, number, seq, status, currency, issue_date, due_date,
                               payment_integration_id, billing_snapshot, notes, base_currency, fx_rate)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(new.client_id)
    .bind(&number)
    .bind(seq)
    .bind(status)
    .bind(new.currency)
    .bind(new.issue_date)
    .bind(new.due_date)
    .bind(new.payment_integration_id)
    .bind(&new.billing_snapshot)
    .bind(&new.notes)
    .bind(base)
    .bind(rate.map(|r| r.factor))
    .execute(&mut *tx)
    .await?;
    insert_items(
        &mut tx,
        tenant_id,
        id,
        new.currency,
        0,
        &new.items,
        base_lines,
    )
    .await?;
    insert_tax_lines(&mut tx, tenant_id, id, &new.taxes).await?;
    let invoice = recalc_locked(&mut tx, tenant_id, id, new.currency).await?;
    tx.commit().await?;
    Ok(invoice)
}

/// Issues a draft: assigns the next number and moves it to `unpaid`.
pub async fn issue_invoice(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<InvoiceRow> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let (_, status) = lock_invoice(&mut tx, tenant_id, id).await?;
    status.transition(InvoiceStatus::Unpaid)?;
    let issue_date: NaiveDate = sqlx::query_scalar("select issue_date from invoices where id = $1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let (number, seq) = allocate_invoice_number(&mut tx, tenant_id, issue_date).await?;
    let row = sqlx::query_as::<_, InvoiceRow>(
        "update invoices set status = 'unpaid', number = $3, seq = $4 where tenant_id = $1 and id = $2 returning *",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(number)
    .bind(seq)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row)
}

/// Recomputes and stores the totals of an invoice (transactional, row-locked).
pub async fn recalculate_invoice(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<InvoiceRow> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let (currency, _) = lock_invoice(&mut tx, tenant_id, id).await?;
    let row = recalc_locked(&mut tx, tenant_id, id, currency).await?;
    tx.commit().await?;
    Ok(row)
}

fn ensure_editable(status: InvoiceStatus) -> DbResult<()> {
    if matches!(status, InvoiceStatus::Draft | InvoiceStatus::Unpaid) {
        Ok(())
    } else {
        Err(CoreError::validation(format!(
            "invoice lines cannot be changed while {status}"
        )))
    }
}

/// Refuses to change what an e-document already states.
pub async fn ensure_not_documented(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<()> {
    let documented: bool = sqlx::query_scalar(
        "select exists (select 1 from einvoice_documents
                         where tenant_id = $1 and invoice_id = $2 and not is_test
                           and status in ('processing', 'issued'))",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_one(db)
    .await?;
    if documented {
        return Err(CoreError::validation(
            "an e-document was issued for this invoice: cancel it before changing the lines",
        ));
    }
    Ok(())
}

/// Appends lines to a draft / unpaid invoice and recalculates.
pub async fn add_invoice_items(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
    items: &[NewInvoiceItem],
) -> DbResult<InvoiceRow> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let inv = lock_invoice_row(&mut tx, tenant_id, id).await?;
    ensure_editable(inv.status)?;
    let currency = inv.currency;
    let next_sort: i32 = sqlx::query_scalar(
        "select coalesce(max(sort_order) + 1, 0) from invoice_items where tenant_id = $1 and invoice_id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    // A floating invoice converts at its own (current) factor; a fixed one
    // converts base amounts once with today's rate.
    let base_lines = if inv.base_currency.is_some_and(|b| b == currency) {
        BaseLines::Identity
    } else if let (true, Some(fx)) = (inv.fx_floating(), inv.fx()) {
        BaseLines::Floating(fx)
    } else {
        match fx::rate_opt(&mut *tx, tenant_id, currency).await? {
            Some(fx) if fx.is_identity() => BaseLines::Identity,
            Some(fx) => BaseLines::Fixed(fx),
            None => BaseLines::Unknown,
        }
    };
    insert_items(
        &mut tx, tenant_id, id, currency, next_sort, items, base_lines,
    )
    .await?;
    let row = recalc_locked(&mut tx, tenant_id, id, currency).await?;
    tx.commit().await?;
    Ok(row)
}

/// Locks and returns an invoice row.
async fn lock_invoice_row(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<InvoiceRow> {
    sqlx::query_as::<_, InvoiceRow>(
        "select * from invoices where tenant_id = $1 and id = $2 for update",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| not_found("invoice", id))
}

/// Re-prices a floating invoice at `fx` (base → invoice currency): every
/// line with a base amount gets `unit_price = fx.convert(base)`, then the
/// totals and taxes are recomputed. Lines without a base amount keep their
/// amounts. Returns the updated invoice, or `None` when the invoice is not
/// floating (paid, cancelled, rate locked, base currency, other currency)
/// or already at that factor.
pub async fn reprice_invoice(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
    fx: &FxRate,
) -> DbResult<Option<InvoiceRow>> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let inv = lock_invoice_row(&mut tx, tenant_id, id).await?;
    if !inv.fx_floating()
        || fx.is_identity()
        || inv.currency != fx.target
        || inv.base_currency != Some(fx.base)
        || inv.fx_rate == Some(fx.factor)
    {
        tx.commit().await?;
        return Ok(None);
    }
    let lines: Vec<(InvoiceItemId, Decimal, Decimal, Option<Vec<Decimal>>)> = sqlx::query_as(
        "select id, quantity, base_unit_price, base_unit_parts from invoice_items
         where tenant_id = $1 and invoice_id = $2 and base_unit_price is not null",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    // Nothing follows the rate: the amounts (and the rate they were made
    // with) stay as they are.
    if lines.is_empty() {
        tx.commit().await?;
        return Ok(None);
    }
    {
        let ids: Vec<InvoiceItemId> = lines.iter().map(|l| l.0).collect();
        let units: Vec<Decimal> = lines
            .iter()
            .map(|l| convert_unit(fx, l.2, l.3.as_deref()))
            .collect();
        let amounts: Vec<Decimal> = lines
            .iter()
            .zip(&units)
            .map(|(l, u)| Money::new(l.1 * *u, inv.currency).round().amount)
            .collect();
        sqlx::query(
            "update invoice_items i set unit_price = u.unit, amount = u.amount
             from unnest($2::uuid[], $3::numeric[], $4::numeric[]) as u(id, unit, amount)
             where i.tenant_id = $1 and i.id = u.id",
        )
        .bind(tenant_id)
        .bind(&ids)
        .bind(&units)
        .bind(&amounts)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("update invoices set fx_rate = $3 where tenant_id = $1 and id = $2")
        .bind(tenant_id)
        .bind(id)
        .bind(fx.factor)
        .execute(&mut *tx)
        .await?;
    let row = recalc_locked(&mut tx, tenant_id, id, inv.currency).await?;
    tx.commit().await?;
    Ok(Some(row))
}

/// Ids of the floating invoices in `currency` (open, rate not locked,
/// another currency than the base one, at least one line with a base
/// amount) whose factor differs from `factor`. Invoices an open mass
/// payment pays are left out: they keep the rate of its combined invoice
/// until it is paid or cancelled.
pub async fn floating_invoices(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    currency: Currency,
    factor: Decimal,
) -> DbResult<Vec<InvoiceId>> {
    Ok(sqlx::query_scalar::<_, InvoiceId>(
        "select i.id from invoices i
         where i.tenant_id = $1 and i.currency = $2 and i.fx_locked_at is null
           and i.status in ('draft', 'unpaid', 'payment_pending', 'collections')
           and i.base_currency is not null and i.base_currency <> i.currency
           and i.fx_rate is distinct from $3
           and exists (select 1 from invoice_items l
                       where l.invoice_id = i.id and l.base_unit_price is not null)
           and not exists (select 1 from mass_payment_items x
                             join mass_payments m on m.id = x.mass_payment_id
                            where x.tenant_id = i.tenant_id and x.invoice_id = i.id
                              and m.status = 'open')
         order by i.id",
    )
    .bind(tenant_id)
    .bind(currency)
    .bind(factor)
    .fetch_all(db)
    .await?)
}

/// Whether `client` has an open invoice whose amounts follow the rate (the
/// client pages refresh a stale rate before showing it).
pub async fn client_has_floating(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    client_id: ClientId,
) -> DbResult<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        "select exists (select 1 from invoices i
                         where i.tenant_id = $1 and i.client_id = $2 and i.fx_locked_at is null
                           and i.status in ('draft', 'unpaid', 'payment_pending', 'collections')
                           and i.base_currency is not null and i.base_currency <> i.currency)",
    )
    .bind(tenant_id)
    .bind(client_id)
    .fetch_one(db)
    .await?)
}

/// Fixes the rate of an invoice: its amounts never follow the rate again
/// (e-invoice issued, payment recorded). Idempotent; `true` when it was
/// floating until now.
pub async fn lock_invoice_rate(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<bool> {
    let res = sqlx::query(
        "update invoices set fx_locked_at = now()
         where tenant_id = $1 and id = $2 and fx_locked_at is null",
    )
    .bind(tenant_id)
    .bind(id)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Removes a line from a draft / unpaid invoice and recalculates.
pub async fn remove_invoice_item(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
    item_id: InvoiceItemId,
) -> DbResult<InvoiceRow> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let (currency, status) = lock_invoice(&mut tx, tenant_id, id).await?;
    ensure_editable(status)?;
    ensure_not_documented(&mut *tx, tenant_id, id).await?;
    sqlx::query("delete from invoice_items where tenant_id = $1 and invoice_id = $2 and id = $3")
        .bind(tenant_id)
        .bind(id)
        .bind(item_id)
        .execute(&mut *tx)
        .await?;
    let row = recalc_locked(&mut tx, tenant_id, id, currency).await?;
    tx.commit().await?;
    Ok(row)
}

/// New values of an invoice line ([`update_invoice_item`]).
#[derive(Debug, Clone, Copy)]
pub struct InvoiceItemEdit<'a> {
    pub description: &'a str,
    pub quantity: Decimal,
    /// In the invoice currency, as typed.
    pub unit_price: Decimal,
    pub taxable: bool,
}

/// Rewrites a line of a draft / unpaid invoice (description, quantity, unit
/// price, taxable) and recalculates. The price is taken as typed in the
/// invoice currency: the line stops following the exchange rate. A negative
/// price makes the line a discount; a positive one turns a discount line
/// back into a manual one. Other line types keep their type.
pub async fn update_invoice_item(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
    item_id: InvoiceItemId,
    edit: &InvoiceItemEdit<'_>,
) -> DbResult<InvoiceRow> {
    let InvoiceItemEdit {
        description,
        quantity,
        unit_price,
        taxable,
    } = *edit;
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let (currency, status) = lock_invoice(&mut tx, tenant_id, id).await?;
    ensure_editable(status)?;
    ensure_not_documented(&mut *tx, tenant_id, id).await?;
    let amount = Money::new(quantity * unit_price, currency).round().amount;
    let res = sqlx::query(
        "update invoice_items
            set description = $4, quantity = $5, unit_price = $6, amount = $7, taxable = $8,
                base_unit_price = null, base_unit_parts = null,
                item_type = case when $6 < 0 then 'discount'
                                 when item_type = 'discount' then 'manual'
                                 else item_type end
          where tenant_id = $1 and invoice_id = $2 and id = $3",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(item_id)
    .bind(description)
    .bind(quantity)
    .bind(unit_price)
    .bind(amount)
    .bind(taxable)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() != 1 {
        return Err(not_found("invoice item", item_id));
    }
    let row = recalc_locked(&mut tx, tenant_id, id, currency).await?;
    tx.commit().await?;
    Ok(row)
}

/// Moves the due date of a draft / unpaid invoice.
pub async fn update_invoice_due_date(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
    due_date: NaiveDate,
) -> DbResult<()> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let (_, status) = lock_invoice(&mut tx, tenant_id, id).await?;
    ensure_editable(status)?;
    sqlx::query("update invoices set due_date = $3 where tenant_id = $1 and id = $2")
        .bind(tenant_id)
        .bind(id)
        .bind(due_date)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Replaces the tax lines of a draft / unpaid invoice and recalculates.
pub async fn set_tax_lines(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: InvoiceId,
    taxes: &[TaxLineInput],
) -> DbResult<InvoiceRow> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    let (currency, status) = lock_invoice(&mut tx, tenant_id, id).await?;
    ensure_editable(status)?;
    sqlx::query("delete from invoice_tax_lines where tenant_id = $1 and invoice_id = $2")
        .bind(tenant_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    insert_tax_lines(&mut tx, tenant_id, id, taxes).await?;
    let row = recalc_locked(&mut tx, tenant_id, id, currency).await?;
    tx.commit().await?;
    Ok(row)
}

// ---------------------------------------------------------------------------
// queries
// ---------------------------------------------------------------------------

/// Invoice by id.
pub async fn get_invoice(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<Option<InvoiceRow>> {
    Ok(
        sqlx::query_as::<_, InvoiceRow>("select * from invoices where tenant_id = $1 and id = $2")
            .bind(tenant_id)
            .bind(id)
            .fetch_optional(db)
            .await?,
    )
}

/// Invoice by number.
pub async fn invoice_by_number(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    number: &str,
) -> DbResult<Option<InvoiceRow>> {
    Ok(sqlx::query_as::<_, InvoiceRow>(
        "select * from invoices where tenant_id = $1 and number = $2",
    )
    .bind(tenant_id)
    .bind(number)
    .fetch_optional(db)
    .await?)
}

/// Lines of an invoice.
pub async fn invoice_items(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<Vec<InvoiceItemRow>> {
    Ok(sqlx::query_as::<_, InvoiceItemRow>(
        "select * from invoice_items where tenant_id = $1 and invoice_id = $2 order by sort_order, id",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_all(db)
    .await?)
}

/// Tax breakdown of an invoice.
pub async fn invoice_tax_lines(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<Vec<InvoiceTaxLineRow>> {
    Ok(sqlx::query_as::<_, InvoiceTaxLineRow>(
        "select * from invoice_tax_lines where tenant_id = $1 and invoice_id = $2 order by sort_order, id",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_all(db)
    .await?)
}

/// An invoice with its lines and tax breakdown.
#[derive(Debug, Clone, PartialEq)]
pub struct InvoiceDetail {
    pub invoice: InvoiceRow,
    pub items: Vec<InvoiceItemRow>,
    pub tax_lines: Vec<InvoiceTaxLineRow>,
}

impl InvoiceDetail {
    /// The base currency when some amounts still follow the exchange rate
    /// (open invoice in another currency, rate not fixed yet).
    pub fn follows_rate(&self) -> Option<Currency> {
        (self.invoice.fx_floating() && self.items.iter().any(|i| i.base_unit_price.is_some()))
            .then_some(self.invoice.base_currency)
            .flatten()
    }
}

/// Invoice + lines + taxes (three queries on one connection).
pub async fn invoice_detail<'a>(
    db: impl Acquire<'a, Database = Postgres>,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<Option<InvoiceDetail>> {
    let mut conn = db.acquire().await?;
    let Some(invoice) = get_invoice(&mut *conn, tenant_id, id).await? else {
        return Ok(None);
    };
    let items = invoice_items(&mut *conn, tenant_id, id).await?;
    let tax_lines = invoice_tax_lines(&mut *conn, tenant_id, id).await?;
    Ok(Some(InvoiceDetail {
        invoice,
        items,
        tax_lines,
    }))
}

/// Filters of [`list_invoices`].
#[derive(Debug, Clone, Default)]
pub struct InvoiceFilter {
    pub client_id: Option<ClientId>,
    pub status: Option<InvoiceStatus>,
    /// Only open invoices due before this date.
    pub overdue_as_of: Option<NaiveDate>,
    /// Matches invoice number, client e-mail or name.
    pub search: Option<String>,
}

/// Invoice list row with the client's display name.
#[derive(Debug, Clone, PartialEq, FromRow)]
pub struct InvoiceListRow {
    #[sqlx(flatten)]
    pub invoice: InvoiceRow,
    pub client_name: String,
}

/// Invoices of a tenant, newest first.
pub async fn list_invoices<'a>(
    db: impl Acquire<'a, Database = Postgres>,
    tenant_id: TenantId,
    filter: &InvoiceFilter,
    page: Page,
) -> DbResult<Paged<InvoiceListRow>> {
    let f = filter.clone();
    let search = f.search.as_deref().map(like_contains);
    fetch_paged(
        db,
        "select i.*, coalesce(nullif(c.company_name, ''), trim(c.first_name || ' ' || c.last_name)) as client_name",
        |qb| {
            qb.push("from invoices i join clients c on c.id = i.client_id where i.tenant_id = ")
                .push_bind(tenant_id);
            if let Some(c) = f.client_id {
                qb.push(" and i.client_id = ").push_bind(c);
            }
            if let Some(s) = f.status {
                qb.push(" and i.status = ").push_bind(s);
            }
            if let Some(d) = f.overdue_as_of {
                qb.push(" and i.status in ('unpaid', 'payment_pending', 'collections') and i.due_date < ")
                    .push_bind(d);
            }
            if let Some(s) = &search {
                qb.push(" and (i.number ilike ")
                    .push_bind(s.clone())
                    .push(" or c.email::text ilike ")
                    .push_bind(s.clone())
                    .push(" or (c.first_name || ' ' || c.last_name) ilike ")
                    .push_bind(s.clone())
                    .push(" or c.company_name ilike ")
                    .push_bind(s.clone())
                    .push(")");
            }
        },
        "i.issue_date desc, i.created_at desc, i.id desc",
        page,
    )
    .await
}

/// Open invoices whose due date is before `as_of` (oldest first) — overdue
/// notices, late fees, suspension.
pub async fn overdue_invoices(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    as_of: NaiveDate,
    limit: i64,
) -> DbResult<Vec<InvoiceRow>> {
    Ok(sqlx::query_as::<_, InvoiceRow>(
        "select * from invoices
         where tenant_id = $1 and status in ('unpaid', 'payment_pending', 'collections') and due_date < $2
          and not exists (select 1 from mass_payments mp where mp.tenant_id = invoices.tenant_id and mp.invoice_id = invoices.id)
         order by due_date, id limit $3",
    )
    .bind(tenant_id)
    .bind(as_of)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// Open invoices due within `[from, to]` (payment reminders).
pub async fn invoices_due_between(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    from: NaiveDate,
    to: NaiveDate,
) -> DbResult<Vec<InvoiceRow>> {
    Ok(sqlx::query_as::<_, InvoiceRow>(
        "select * from invoices
         where tenant_id = $1 and status in ('unpaid', 'payment_pending') and due_date between $2 and $3
          and not exists (select 1 from mass_payments mp where mp.tenant_id = invoices.tenant_id and mp.invoice_id = invoices.id)
         order by due_date, id",
    )
    .bind(tenant_id)
    .bind(from)
    .bind(to)
    .fetch_all(db)
    .await?)
}

/// The open invoice that bills `service_id` for the period starting at `period_start`, if any.
pub async fn open_invoice_for_service_period(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    service_id: ServiceId,
    period_start: NaiveDate,
) -> DbResult<Option<InvoiceRow>> {
    Ok(sqlx::query_as::<_, InvoiceRow>(
        "select i.* from invoices i
         where i.tenant_id = $1 and i.status <> 'cancelled'
           and exists (select 1 from invoice_items ii
                       where ii.invoice_id = i.id and ii.service_id = $2 and ii.period_start = $3)
         order by i.created_at desc limit 1",
    )
    .bind(tenant_id)
    .bind(service_id)
    .bind(period_start)
    .fetch_optional(db)
    .await?)
}

/// Moves an invoice from one of `from` to `to` (optimistic; every `from → to`
/// must be allowed by `InvoiceStatus::transition`, else `InvalidTransition`). Stamps `paid_at`, `cancelled_at`, `refunded_at`.
pub async fn transition_invoice(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: InvoiceId,
    from: &[InvoiceStatus],
    to: InvoiceStatus,
) -> DbResult<bool> {
    for f in from {
        f.transition(to)?;
    }
    let res = sqlx::query(
        "update invoices set status = $4,
                paid_at = case when $4 = 'paid' then coalesce(paid_at, now()) else paid_at end,
                fx_locked_at = case when $4 = 'paid' then coalesce(fx_locked_at, now()) else fx_locked_at end,
                cancelled_at = case when $4 = 'cancelled' then now() else cancelled_at end,
                refunded_at = case when $4 in ('refunded', 'partially_refunded') then now() else refunded_at end
         where tenant_id = $1 and id = $2 and status = any($3)",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(from)
    .bind(to)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Cancels a draft / open invoice that holds no money (nothing paid, no
/// credit applied); `false` otherwise. Staff cancels go through
/// [`super::payments::cancel_invoice_with_credit`], which gives applied
/// credit back and refuses while a payment is in flight.
pub async fn cancel_invoice(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<bool> {
    let from = [
        InvoiceStatus::Draft,
        InvoiceStatus::Unpaid,
        InvoiceStatus::PaymentPending,
        InvoiceStatus::Collections,
    ];
    for f in &from {
        f.transition(InvoiceStatus::Cancelled)?;
    }
    // The invoice's open offline (bank transfer) attempts close with it.
    let cancelled = sqlx::query_scalar::<_, i64>(
        "with c as (
            update invoices set status = 'cancelled', cancelled_at = now()
             where tenant_id = $1 and id = $2 and status = any($3)
               and amount_paid = 0 and credit_applied = 0
             returning id),
         closed as (
            update payment_attempts a set status = 'cancelled'
              from c
             where a.tenant_id = $1 and a.invoice_id = c.id and a.offline
               and a.status in ('started', 'pending'))
         select count(*) from c",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(&from[..])
    .fetch_one(db)
    .await?;
    Ok(cancelled == 1)
}

/// Counts a reminder e-mail.
pub async fn record_reminder(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: InvoiceId,
) -> DbResult<bool> {
    let res = sqlx::query(
        "update invoices set reminder_count = reminder_count + 1, last_reminder_at = now()
         where tenant_id = $1 and id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Updates client-visible / staff notes and the preferred gateway.
pub async fn update_invoice_meta(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: InvoiceId,
    notes: Option<&str>,
    admin_notes: Option<&str>,
    payment_integration_id: Option<IntegrationId>,
) -> DbResult<bool> {
    let res = sqlx::query(
        "update invoices set notes = $3, admin_notes = $4, payment_integration_id = $5 where tenant_id = $1 and id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(notes)
    .bind(admin_notes)
    .bind(payment_integration_id)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn line(amount: Decimal, taxable: bool) -> TotalsLine {
        TotalsLine {
            amount,
            taxable,
            is_discount: amount < Decimal::ZERO,
        }
    }

    #[test]
    fn kdv_20_percent() {
        let t = compute_totals(
            Currency::TRY,
            &[line(dec!(89.90), true), line(dec!(10.00), false)],
            &[TotalsTax {
                rate: dec!(20),
                is_compound: false,
            }],
        );
        assert_eq!(t.subtotal, dec!(99.90));
        assert_eq!(t.taxes, vec![(dec!(89.90), dec!(17.98))]);
        assert_eq!(t.tax_total, dec!(17.98));
        assert_eq!(t.total, dec!(117.88));
        assert_eq!(t.discount_total, dec!(0));
    }

    #[test]
    fn compound_tax_and_discount() {
        let t = compute_totals(
            Currency::USD,
            &[line(dec!(100), true), line(dec!(-10), true)],
            &[
                TotalsTax {
                    rate: dec!(10),
                    is_compound: false,
                },
                TotalsTax {
                    rate: dec!(5),
                    is_compound: true,
                },
            ],
        );
        assert_eq!(t.subtotal, dec!(90));
        assert_eq!(t.discount_total, dec!(10));
        // 10% of 90 = 9; 5% of (90 + 9) = 4.95.
        assert_eq!(
            t.taxes,
            vec![(dec!(90), dec!(9.00)), (dec!(99.00), dec!(4.95))]
        );
        assert_eq!(t.total, dec!(103.95));
    }

    #[test]
    fn rounding_half_away_from_zero() {
        let t = compute_totals(
            Currency::TRY,
            &[line(dec!(0.125), true)],
            &[TotalsTax {
                rate: dec!(20),
                is_compound: false,
            }],
        );
        // base rounds to 0.13, tax = 0.026 → 0.03.
        assert_eq!(t.taxes[0], (dec!(0.13), dec!(0.03)));
    }

    #[test]
    fn number_format() {
        assert_eq!(format_invoice_number("INV-", None, 42, 6), "INV-000042");
        assert_eq!(
            format_invoice_number("HOS", Some(2026), 7, 9),
            "HOS2026000000007"
        );
        assert_eq!(format_invoice_number("", None, 1234567, 3), "1234567");
    }
}
