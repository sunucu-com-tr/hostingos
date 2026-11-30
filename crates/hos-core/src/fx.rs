//! Exchange rates: deriving prices in other currencies from the base
//! currency.
//!
//! Every price of a company is entered in its **base currency** (the
//! default currency of the installation). An amount in any other currency is
//! derived, never stored as a price of its own:
//!
//! ```text
//! amount = round(base_amount × rate × (1 + margin / 100))
//! ```
//!
//! `rate` is the value of one base unit in the other currency, `margin` a
//! percentage the company adds on top, and the result is rounded
//! half-away-from-zero to the currency's minor unit (the same rounding as
//! every invoice amount, [`Money::round`]).
//!
//! The product `rate × (1 + margin / 100)` is the **factor** of an
//! [`FxRate`]; it is rounded to [`FACTOR_SCALE`] decimals once, so the factor
//! stored on an invoice reproduces its amounts exactly.

use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

use crate::money::{Currency, Money, MoneyError};

/// Decimal places of a conversion factor (`numeric(20, 10)` in the database).
pub const FACTOR_SCALE: u32 = 10;

/// Conversion from the base currency to `target`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FxRate {
    /// The base currency prices are entered in.
    pub base: Currency,
    /// The currency amounts are derived in.
    pub target: Currency,
    /// `rate × (1 + margin / 100)`, rounded to [`FACTOR_SCALE`] decimals.
    pub factor: Decimal,
}

impl FxRate {
    /// No conversion (`target` is the base currency).
    pub fn identity(currency: Currency) -> Self {
        Self {
            base: currency,
            target: currency,
            factor: Decimal::ONE,
        }
    }

    /// Conversion with `rate` (one base unit in `target`) plus `margin_percent`.
    /// The base currency itself always converts 1:1, whatever it is given.
    pub fn new(
        base: Currency,
        target: Currency,
        rate: Decimal,
        margin_percent: Decimal,
    ) -> Result<Self, MoneyError> {
        if base == target {
            return Ok(Self::identity(base));
        }
        let factor = factor(rate, margin_percent)?;
        Ok(Self {
            base,
            target,
            factor,
        })
    }

    /// A conversion with a stored factor (an invoice's or a payment
    /// attempt's `fx_rate`).
    pub fn with_factor(
        base: Currency,
        target: Currency,
        factor: Decimal,
    ) -> Result<Self, MoneyError> {
        if base == target {
            return Ok(Self::identity(base));
        }
        if factor <= Decimal::ZERO {
            return Err(MoneyError::InvalidAmount(factor.to_string()));
        }
        Ok(Self {
            base,
            target,
            factor: round_factor(factor),
        })
    }

    /// Whether `target` is the base currency (amounts are left unchanged).
    pub fn is_identity(&self) -> bool {
        self.base == self.target
    }

    /// `amount` (in the base currency) in the target currency: rounded to
    /// the target's minor unit, except for the identity conversion, which
    /// returns `amount` untouched.
    pub fn convert(&self, amount: Decimal) -> Decimal {
        if self.is_identity() {
            return amount;
        }
        Money::new(amount * self.factor, self.target).round().amount
    }

    /// The sum of `parts` (base-currency amounts) each converted on its own
    /// with [`convert`](Self::convert): the converted amount of something
    /// shown as several lines (a product and its options) is the sum of the
    /// lines shown, never the whole converted at once.
    pub fn convert_parts(&self, parts: &[Decimal]) -> Decimal {
        parts.iter().map(|p| self.convert(*p)).sum()
    }

    /// `amount` (a base-currency price that includes configurable options
    /// worth `options`) converted part by part ([`option_parts`]), exactly
    /// as the first charge of the same product converted it: a renewal price
    /// stays equal to the first charge at the same rate.
    pub fn convert_with_options(&self, amount: Decimal, options: &[Decimal]) -> Decimal {
        self.convert_parts(&option_parts(amount, options))
    }

    /// [`convert`](Self::convert) of an optional amount.
    pub fn convert_opt(&self, amount: Option<Decimal>) -> Option<Decimal> {
        amount.map(|a| self.convert(a))
    }

    /// An amount in the target currency expressed in the base currency
    /// (`amount / factor`, rounded to the base's minor unit). Used where a
    /// value typed in another currency must be priced in the base one (a
    /// fixed coupon defined in another currency, a percentage fee on an
    /// invoice total).
    pub fn to_base(&self, amount: Decimal) -> Decimal {
        if self.is_identity() {
            return amount;
        }
        Money::new(amount / self.factor, self.base).round().amount
    }
}

/// The parts of `amount` — a base-currency price that includes configurable
/// options worth `options` (each already × quantity) — that are converted one
/// by one: the rest (the product's own price, less a recurring discount)
/// first, then each option. `[amount]` (converted as one amount) when there
/// are no options, or when they do not fit in `amount` (a lower price set by
/// hand). The parts always add up to `amount`.
pub fn option_parts(amount: Decimal, options: &[Decimal]) -> Vec<Decimal> {
    if options.is_empty() || options.iter().any(|o| *o < Decimal::ZERO) {
        return vec![amount];
    }
    let rest = amount - options.iter().sum::<Decimal>();
    if rest < Decimal::ZERO {
        return vec![amount];
    }
    let mut parts = Vec::with_capacity(options.len() + 1);
    parts.push(rest);
    parts.extend_from_slice(options);
    parts
}

/// `rate × (1 + margin / 100)` rounded to [`FACTOR_SCALE`] decimals; the rate
/// must be positive and the margin above −100 %.
pub fn factor(rate: Decimal, margin_percent: Decimal) -> Result<Decimal, MoneyError> {
    if rate <= Decimal::ZERO {
        return Err(MoneyError::InvalidAmount(rate.to_string()));
    }
    let multiplier = Decimal::ONE + margin_percent / Decimal::ONE_HUNDRED;
    if multiplier <= Decimal::ZERO {
        return Err(MoneyError::InvalidAmount(margin_percent.to_string()));
    }
    let f = rate.checked_mul(multiplier).ok_or(MoneyError::Overflow)?;
    let f = round_factor(f);
    if f <= Decimal::ZERO {
        return Err(MoneyError::InvalidAmount(rate.to_string()));
    }
    Ok(f)
}

/// Rounds a rate or factor to [`FACTOR_SCALE`] decimals (half away from zero).
pub fn round_factor(d: Decimal) -> Decimal {
    d.round_dp_with_strategy(FACTOR_SCALE, RoundingStrategy::MidpointAwayFromZero)
        .normalize()
}

/// Cross rate through a common quote currency: `base_quote` and
/// `target_quote` are the prices of one base / target unit in the quote
/// currency (TCMB quotes Turkish lira per foreign unit). Returns the value of
/// one base unit in the target currency, rounded to [`FACTOR_SCALE`] decimals.
pub fn cross_rate(base_quote: Decimal, target_quote: Decimal) -> Result<Decimal, MoneyError> {
    if base_quote <= Decimal::ZERO || target_quote <= Decimal::ZERO {
        return Err(MoneyError::DivisionByZero);
    }
    let r = base_quote
        .checked_div(target_quote)
        .ok_or(MoneyError::Overflow)?;
    let r = round_factor(r);
    if r <= Decimal::ZERO {
        return Err(MoneyError::InvalidAmount(r.to_string()));
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    #[test]
    fn identity_leaves_amounts_untouched() {
        let fx = FxRate::new(Currency::USD, Currency::USD, dec!(42), dec!(5)).unwrap();
        assert!(fx.is_identity());
        assert_eq!(fx.factor, Decimal::ONE);
        // Not even rounded: base prices may carry more decimals.
        assert_eq!(fx.convert(dec!(9.995)), dec!(9.995));
        assert_eq!(fx.to_base(dec!(1.234567)), dec!(1.234567));
    }

    #[test]
    fn conversion_applies_rate_and_margin_then_rounds() {
        // 1 USD = 50.6955 TRY (TCMB döviz satış), no margin.
        let fx = FxRate::new(Currency::USD, Currency::TRY, dec!(50.6955), dec!(0)).unwrap();
        assert_eq!(fx.factor, dec!(50.6955));
        assert_eq!(fx.convert(dec!(10)), dec!(506.96)); // 506.955 → half away from zero
        assert_eq!(fx.convert(dec!(4.99)), dec!(252.97)); // 252.970545
        // 3 % margin.
        let fx = FxRate::new(Currency::USD, Currency::TRY, dec!(50.6955), dec!(3)).unwrap();
        assert_eq!(fx.factor, dec!(52.216365));
        assert_eq!(fx.convert(dec!(10)), dec!(522.16)); // 522.16365
        assert_eq!(fx.convert(dec!(0.01)), dec!(0.52));
        // Negative amounts (discount lines) round symmetrically.
        assert_eq!(fx.convert(dec!(-10)), dec!(-522.16));
        assert_eq!(fx.convert(Decimal::ZERO), Decimal::ZERO);
    }

    #[test]
    fn rounding_follows_the_target_minor_unit() {
        let jpy = FxRate::new(
            Currency::USD,
            Currency::new("JPY").unwrap(),
            dec!(159.04),
            dec!(0),
        )
        .unwrap();
        assert_eq!(jpy.convert(dec!(9.99)), dec!(1589)); // 1588.8096
        let kwd = FxRate::new(
            Currency::TRY,
            Currency::new("KWD").unwrap(),
            dec!(0.0060593),
            dec!(0),
        )
        .unwrap();
        assert_eq!(kwd.convert(dec!(1000)), dec!(6.059)); // 6.0593
        // The midpoint goes away from zero.
        let half = FxRate::new(Currency::USD, Currency::EUR, dec!(0.5), dec!(0)).unwrap();
        assert_eq!(half.convert(dec!(0.01)), dec!(0.01)); // 0.005
        assert_eq!(half.convert(dec!(-0.01)), dec!(-0.01));
    }

    #[test]
    fn factor_is_rounded_to_ten_decimals() {
        // TRY base → USD: 1 / 50.6955.
        let r = cross_rate(Decimal::ONE, dec!(50.6955)).unwrap();
        assert_eq!(r, dec!(0.0197256167));
        let fx = FxRate::new(Currency::TRY, Currency::USD, r, dec!(2.5)).unwrap();
        assert_eq!(fx.factor, dec!(0.0202187571)); // 0.019725616711.. × 1.025
        assert_eq!(fx.convert(dec!(1000)), dec!(20.22));
        // A stored factor is reused as is.
        let again = FxRate::with_factor(Currency::TRY, Currency::USD, fx.factor).unwrap();
        assert_eq!(again, fx);
    }

    #[test]
    fn cross_rates_go_through_the_quote_currency() {
        // TCMB: 1 USD = 50.6955 TRY, 1 EUR = 55.6058 TRY → 1 USD = 0.911693... EUR.
        let usd_eur = cross_rate(dec!(50.6955), dec!(55.6058)).unwrap();
        assert_eq!(usd_eur, dec!(0.9116944635));
        let eur_usd = cross_rate(dec!(55.6058), dec!(50.6955)).unwrap();
        assert_eq!(eur_usd, dec!(1.0968586955));
        // JPY is quoted per 100 units: 31.8744 / 100.
        let usd_jpy = cross_rate(dec!(50.6955), dec!(0.318744)).unwrap();
        assert_eq!(usd_jpy, dec!(159.0476997214));
        assert!(cross_rate(Decimal::ZERO, dec!(1)).is_err());
        assert!(cross_rate(dec!(1), dec!(-1)).is_err());
    }

    #[test]
    fn to_base_inverts_the_conversion() {
        let fx = FxRate::new(Currency::USD, Currency::TRY, dec!(40), dec!(0)).unwrap();
        assert_eq!(fx.to_base(dec!(100)), dec!(2.50));
        assert_eq!(fx.to_base(dec!(1)), dec!(0.03)); // 0.025
        assert_eq!(fx.convert(fx.to_base(dec!(100))), dec!(100));
    }

    #[test]
    fn prices_with_options_convert_part_by_part() {
        // 59 + 8 + 40 USD at 50.6955: 2991.03 + 405.56 + 2027.82, never the
        // 107 USD at once (5424.42).
        let fx = FxRate::with_factor(Currency::USD, Currency::TRY, dec!(50.6955)).unwrap();
        assert_eq!(
            option_parts(dec!(107), &[dec!(8), dec!(40)]),
            vec![dec!(59), dec!(8), dec!(40)]
        );
        assert_eq!(
            fx.convert_with_options(dec!(107), &[dec!(8), dec!(40)]),
            dec!(5424.41)
        );
        assert_eq!(fx.convert_with_options(dec!(107), &[]), dec!(5424.42));
        // Options that do not fit (a lower price set by hand) or a negative
        // one: one amount.
        assert_eq!(option_parts(dec!(30), &[dec!(8), dec!(40)]), vec![dec!(30)]);
        assert_eq!(option_parts(dec!(30), &[dec!(-8)]), vec![dec!(30)]);
        // The identity conversion leaves the amount as it is.
        let same = FxRate::identity(Currency::USD);
        assert_eq!(
            same.convert_with_options(dec!(107), &[dec!(8), dec!(40)]),
            dec!(107)
        );
    }

    #[test]
    fn invalid_rates_and_margins_are_refused() {
        assert!(FxRate::new(Currency::USD, Currency::TRY, Decimal::ZERO, dec!(0)).is_err());
        assert!(FxRate::new(Currency::USD, Currency::TRY, dec!(-1), dec!(0)).is_err());
        assert!(FxRate::new(Currency::USD, Currency::TRY, dec!(40), dec!(-100)).is_err());
        assert!(FxRate::with_factor(Currency::USD, Currency::TRY, Decimal::ZERO).is_err());
        // Identity ignores the rate entirely.
        assert!(FxRate::new(Currency::USD, Currency::USD, Decimal::ZERO, dec!(0)).is_ok());
    }
}
