//! Locale-aware formatting of amounts and dates for e-mails and notifications
//! (hos-mail templates receive pre-formatted strings).

use chrono::NaiveDate;
use hos_core::domain::Locale;
#[cfg(test)]
use hos_core::money::Currency;
use hos_core::money::Money;

/// `1.250,00 ₺` (tr) / `₺1,250.00` (en), as on the pages; unknown currencies
/// get the code as suffix.
pub fn money(m: &Money, locale: Locale) -> String {
    hos_core::money::format_money(m, locale)
}

/// `30.11.2026` (tr) / `2026-11-30` (en).
pub fn date(d: NaiveDate, locale: Locale) -> String {
    match locale {
        Locale::Tr => d.format("%d.%m.%Y").to_string(),
        Locale::En => d.format("%Y-%m-%d").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    #[test]
    fn formats() {
        let m = Money::new(dec!(1250), Currency::TRY);
        assert_eq!(money(&m, Locale::Tr), "1.250,00 ₺");
        assert_eq!(money(&m, Locale::En), "₺1,250.00");
        let big = Money::new(dec!(-1234567.891), Currency::USD);
        assert_eq!(money(&big, Locale::En), "-$1,234,567.89");
        let jpy = Money::new(dec!(500), Currency::new("JPY").unwrap());
        assert_eq!(money(&jpy, Locale::En), "500 JPY");
        let d = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
        assert_eq!(date(d, Locale::Tr), "30.11.2026");
        assert_eq!(date(d, Locale::En), "2026-11-30");
    }
}
