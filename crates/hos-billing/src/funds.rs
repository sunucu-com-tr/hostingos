//! Limits of client credit top-ups ("add funds"): per top-up minimum and
//! maximum and a cap on the resulting credit balance (`billing.add_funds_min`,
//! `billing.add_funds_max`, `billing.credit_balance_max`; `0` = no cap).
//! The absolute bounds 1 – 1,000,000 always apply.
//!
//! The settings are amounts in the base currency; a client tops up in the
//! account's currency, so [`FundsLimits::load_in`] converts them at the
//! current rate (as every price is) before they are shown or checked.

use std::collections::BTreeMap;

use hos_core::CoreError;
use hos_core::fx::FxRate;
use hos_core::ids::TenantId;
use hos_core::money::Currency;
use hos_db::repo::platform;
use rust_decimal::Decimal;
use serde_json::Value;
use sqlx::{PgConnection, PgExecutor};

use crate::BillingResult;

/// Why a top-up is refused (amounts in the currency the limits are in).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FundsProblem {
    /// Outside the per-top-up minimum / maximum.
    Range { min: Decimal, max: Decimal },
    /// The credit balance would exceed `cap`.
    BalanceCap { cap: Decimal },
}

/// Top-up limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FundsLimits {
    pub min: Decimal,
    pub max: Decimal,
    /// Largest credit balance a top-up may lead to; zero = no cap.
    pub balance_cap: Decimal,
}

impl Default for FundsLimits {
    fn default() -> Self {
        Self {
            min: Decimal::ONE,
            max: Decimal::from(1_000_000),
            balance_cap: Decimal::ZERO,
        }
    }
}

fn dec(v: &Value) -> Option<Decimal> {
    match v {
        Value::String(s) => s.trim().parse().ok(),
        Value::Number(n) => n.to_string().parse().ok(),
        _ => None,
    }
}

impl FundsLimits {
    /// From stored settings, clamped to the absolute bounds.
    pub fn from_map(map: &BTreeMap<String, Value>) -> Self {
        let d = Self::default();
        let get = |k: &str| map.get(k).and_then(dec).filter(|v| *v >= Decimal::ZERO);
        let min = get("billing.add_funds_min")
            .unwrap_or(d.min)
            .clamp(d.min, d.max);
        let max = get("billing.add_funds_max")
            .unwrap_or(d.max)
            .clamp(min, d.max);
        Self {
            min,
            max,
            balance_cap: get("billing.credit_balance_max").unwrap_or(Decimal::ZERO),
        }
    }

    /// Loads the tenant's limits.
    pub async fn load(db: impl PgExecutor<'_>, tenant_id: TenantId) -> BillingResult<Self> {
        Ok(Self::from_map(
            &platform::get_settings(db, tenant_id, "billing.").await?,
        ))
    }

    /// The limits (base-currency amounts) in another currency: each one
    /// converted with `fx` like a price. `None` (no rate for the currency)
    /// leaves them unchanged.
    pub fn in_currency(&self, fx: Option<&FxRate>) -> Self {
        let Some(fx) = fx.filter(|f| !f.is_identity()) else {
            return *self;
        };
        Self {
            min: fx.convert(self.min),
            max: fx.convert(self.max),
            balance_cap: fx.convert(self.balance_cap),
        }
    }

    /// The tenant's limits in `currency` (see [`FundsLimits::in_currency`]).
    pub async fn load_in(
        conn: &mut PgConnection,
        tenant_id: TenantId,
        currency: Currency,
    ) -> BillingResult<Self> {
        let limits = Self::load(&mut *conn, tenant_id).await?;
        let fx = hos_db::repo::fx::rate_opt(&mut *conn, tenant_id, currency).await?;
        Ok(limits.in_currency(fx.as_ref()))
    }

    /// Why a top-up of `amount` on a current credit balance of `balance`
    /// is refused, if it is.
    pub fn problem(&self, amount: Decimal, balance: Decimal) -> Option<FundsProblem> {
        if amount < self.min || amount > self.max {
            return Some(FundsProblem::Range {
                min: self.min,
                max: self.max,
            });
        }
        if self.balance_cap > Decimal::ZERO && balance + amount > self.balance_cap {
            return Some(FundsProblem::BalanceCap {
                cap: self.balance_cap,
            });
        }
        None
    }

    /// Checks a top-up of `amount` on a current credit balance of `balance`.
    pub fn check(&self, amount: Decimal, balance: Decimal) -> Result<(), CoreError> {
        match self.problem(amount, balance) {
            None => Ok(()),
            Some(FundsProblem::Range { min, max }) => Err(CoreError::validation(format!(
                "the amount must be between {} and {}",
                min.normalize(),
                max.normalize()
            ))),
            Some(FundsProblem::BalanceCap { cap }) => Err(CoreError::validation(format!(
                "the credit balance may not exceed {}",
                cap.normalize()
            ))),
        }
    }

    /// Part of `amount` of credit arriving outside a top-up (what a mass
    /// payment's combined invoice no longer needed) that a top-up of the
    /// same amount would not have been allowed: over the per-top-up maximum
    /// or over the balance cap, on a balance of `balance` before it. The
    /// minimum does not apply (a small leftover is fine).
    pub fn excess(&self, amount: Decimal, balance: Decimal) -> Decimal {
        let amount = amount.max(Decimal::ZERO);
        let over_max = amount - self.max;
        let over_cap = if self.balance_cap > Decimal::ZERO {
            balance.max(Decimal::ZERO) + amount - self.balance_cap
        } else {
            Decimal::ZERO
        };
        over_max.max(over_cap).clamp(Decimal::ZERO, amount)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn limits() {
        let mut m = BTreeMap::new();
        assert_eq!(FundsLimits::from_map(&m), FundsLimits::default());
        m.insert("billing.add_funds_min".into(), json!("50"));
        m.insert("billing.add_funds_max".into(), json!("20"));
        m.insert("billing.credit_balance_max".into(), json!("500"));
        let l = FundsLimits::from_map(&m);
        assert_eq!(l.min, Decimal::from(50));
        assert_eq!(l.max, Decimal::from(50), "max never below min");
        assert!(l.check(Decimal::from(50), Decimal::from(400)).is_ok());
        assert!(
            l.check(Decimal::from(50), Decimal::from(451)).is_err(),
            "cap"
        );
        assert!(l.check(Decimal::from(49), Decimal::ZERO).is_err());
        m.insert("billing.add_funds_min".into(), json!("-5"));
        assert_eq!(FundsLimits::from_map(&m).min, Decimal::ONE);
    }

    #[test]
    fn excess_of_leftover_credit() {
        let mut m = BTreeMap::new();
        m.insert("billing.add_funds_max".into(), json!("200"));
        m.insert("billing.credit_balance_max".into(), json!("500"));
        let l = FundsLimits::from_map(&m);
        let d = |v: i64| Decimal::from(v);
        assert_eq!(l.excess(d(5), d(0)), d(0), "no minimum for leftovers");
        assert_eq!(l.excess(d(150), d(300)), d(0));
        assert_eq!(l.excess(d(150), d(400)), d(50), "over the cap");
        assert_eq!(l.excess(d(260), d(0)), d(60), "over the top-up maximum");
        assert_eq!(
            l.excess(d(100), d(-50)),
            d(0),
            "a negative balance counts as zero"
        );
        assert_eq!(FundsLimits::default().excess(d(900_000), d(0)), d(0));
    }

    #[test]
    fn limits_in_the_client_currency() {
        use rust_decimal_macros::dec;
        let mut m = BTreeMap::new();
        m.insert("billing.add_funds_min".into(), json!("10"));
        m.insert("billing.add_funds_max".into(), json!("500"));
        m.insert("billing.credit_balance_max".into(), json!("1000"));
        let base = FundsLimits::from_map(&m);
        // USD base, client in TRY at 50.6955.
        let fx = FxRate::new(Currency::USD, Currency::TRY, dec!(50.6955), dec!(0)).unwrap();
        let l = base.in_currency(Some(&fx));
        assert_eq!(l.min, dec!(506.96));
        assert_eq!(l.max, dec!(25347.75));
        assert_eq!(l.balance_cap, dec!(50695.50));
        // The minimum shown is accepted exactly; a lira less is not.
        assert!(l.check(dec!(506.96), Decimal::ZERO).is_ok());
        assert_eq!(
            l.problem(dec!(505.96), Decimal::ZERO),
            Some(FundsProblem::Range {
                min: dec!(506.96),
                max: dec!(25347.75)
            })
        );
        assert_eq!(
            l.problem(dec!(1000), dec!(50000)),
            Some(FundsProblem::BalanceCap {
                cap: dec!(50695.50)
            })
        );
        // No rate, or the base currency itself: unchanged.
        assert_eq!(base.in_currency(None), base);
        assert_eq!(
            base.in_currency(Some(&FxRate::identity(Currency::USD))),
            base
        );
    }
}
