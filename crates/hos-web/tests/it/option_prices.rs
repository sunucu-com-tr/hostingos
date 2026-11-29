//! Configurable option prices. Like every price they are entered in the
//! base currency only and converted with the exchange rate for the others:
//!
//! * the admin forms show and accept `price_<BASE>_<cycle>` only; the older
//!   un-prefixed `price_<cycle>` still means the base currency, fields of
//!   other currencies are ignored, an absent field leaves a price alone, an
//!   empty one clears it;
//! * pricing converts the base price (product and option together) into the
//!   cart currency; a cycle the value has no price for is free, an explicit
//!   zero is free;
//! * the storefront offers every value in every currency.

use crate::biz_support::{post, staff};
use crate::common::TestApp;
use hos_billing::{QuoteItem, QuoteRequest};
use hos_core::domain::ProductType;
use hos_core::ids::{ConfigOptionGroupId, ConfigOptionId, ProductId};
use hos_core::money::{BillingCycle, Currency};
use hos_db::enums::ConfigOptionType;
use hos_db::ids::ConfigOptionValueId;
use hos_db::repo::{admin, catalog};
use http::StatusCode;
use rust_decimal::Decimal;
use serde_json::json;

/// The base currency and a second, active one at rate 0.04 (manual).
async fn currencies(app: &TestApp) -> (Currency, Currency) {
    let default = catalog::list_currencies(app.pool(), app.tenant_id, true)
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.is_default)
        .map_or(Currency::TRY, |c| c.code);
    let other = if default == Currency::EUR {
        Currency::USD
    } else {
        Currency::EUR
    };
    catalog::upsert_currency(
        app.pool(),
        app.tenant_id,
        &catalog::CurrencyInput {
            code: other,
            name: other.as_str().into(),
            symbol: other.as_str().into(),
            prefix: String::new(),
            suffix: format!(" {}", other.as_str()),
            decimals: 2,
            exchange_rate: Decimal::new(4, 2),
            is_default: false,
            sort_order: 5,
        },
    )
    .await
    .expect("currency");
    admin::set_currency_active(app.pool(), app.tenant_id, other, true)
        .await
        .expect("active");
    (default, other)
}

/// A product page `/opsiyon-sunucular/opsiyon-vps` priced monthly (500) and
/// annually (5000) in the base currency, with an option group "RAM".
async fn product_with_option(
    app: &TestApp,
    default: Currency,
) -> (ProductId, ConfigOptionGroupId, ConfigOptionId) {
    let group = catalog::create_product_group(
        app.pool(),
        app.tenant_id,
        &catalog::ProductGroupInput {
            slug: "opsiyon-sunucular".into(),
            name: "Opsiyon Sunucular".into(),
            tagline: None,
            description: None,
            translations: json!({}),
            icon: None,
            is_hidden: false,
            sort_order: 0,
        },
    )
    .await
    .expect("group");
    let product = catalog::create_product(
        app.pool(),
        app.tenant_id,
        &catalog::ProductInput::new(
            "opsiyon-vps",
            "Opsiyon VPS",
            ProductType::Vps,
            Some(group.id),
        ),
    )
    .await
    .expect("product");
    for (cycle, price) in [(BillingCycle::Monthly, 500), (BillingCycle::Annual, 5000)] {
        catalog::set_product_price(
            app.pool(),
            app.tenant_id,
            product.id,
            default,
            cycle,
            Decimal::from(price),
            Decimal::ZERO,
        )
        .await
        .expect("price");
    }
    let options = catalog::create_config_option_group(app.pool(), app.tenant_id, "Kaynak", None)
        .await
        .expect("option group");
    catalog::attach_config_group(app.pool(), app.tenant_id, options, product.id)
        .await
        .expect("attach");
    let ram = catalog::create_config_option(
        app.pool(),
        app.tenant_id,
        options,
        "RAM",
        ConfigOptionType::Dropdown,
        Some("memory_mb"),
        &json!({}),
        0,
    )
    .await
    .expect("option");
    (product.id, options, ram)
}

async fn value(
    app: &TestApp,
    option: ConfigOptionId,
    label: &str,
    sort: i32,
) -> ConfigOptionValueId {
    catalog::create_config_option_value(
        app.pool(),
        app.tenant_id,
        option,
        label,
        label,
        &json!({}),
        sort,
    )
    .await
    .expect("value")
}

async fn price(
    app: &TestApp,
    vid: ConfigOptionValueId,
    cur: Currency,
    cycle: BillingCycle,
    amount: i64,
) {
    catalog::set_config_option_price(
        app.pool(),
        app.tenant_id,
        vid,
        cur,
        cycle,
        Decimal::from(amount),
        Decimal::ZERO,
    )
    .await
    .expect("option price");
}

/// `(currency, cycle) → price` of one value.
async fn stored(
    app: &TestApp,
    group: ConfigOptionGroupId,
    vid: ConfigOptionValueId,
) -> Vec<(Currency, BillingCycle, Decimal)> {
    let mut rows: Vec<_> = admin::group_value_prices(app.pool(), app.tenant_id, group)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.value_id == vid)
        .map(|r| (r.currency, r.billing_cycle, r.price.normalize()))
        .collect();
    rows.sort_by_key(|(c, cy, _)| (c.as_str().to_owned(), cy.as_str().to_owned()));
    rows
}

#[tokio::test]
async fn option_value_prices_are_entered_in_the_base_currency() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (default, other) = currencies(&app).await;
    let (_product, group, ram) = product_with_option(&app, default).await;
    let csrf = staff(&mut app, "owner").await;
    let (d, o) = (default.as_str(), other.as_str());
    let page = format!("/admin/catalog/options/{group}");

    // A new value: the base price is stored, another currency's field is
    // ignored (it is derived from the base price).
    let r = post(
        &mut app,
        &format!("/admin/catalog/options/{group}/options/{ram}/values"),
        &csrf,
        &[
            ("label", "8 GB"),
            ("value", "8192"),
            (&format!("price_{d}_monthly"), "100"),
            (&format!("price_{o}_monthly"), "4"),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let vid = admin::group_option_values(app.pool(), app.tenant_id, group, default)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.label.as_deref() == Some("8 GB"))
        .and_then(|r| r.value_id)
        .expect("value created");
    let m = BillingCycle::Monthly;
    assert_eq!(
        stored(&app, group, vid).await,
        vec![(default, m, Decimal::from(100))],
        "only the base price is stored"
    );

    // The form shows the base currency only.
    let res = app.get(&page).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(
        res.body
            .contains(&format!("name=\"price_{d}_monthly\" value=\"100\"")),
        "base price shown"
    );
    assert!(res.body.contains(&format!("name=\"setup_{d}_monthly\"")));
    assert!(
        !res.body.contains(&format!("name=\"price_{o}_")),
        "no field for another currency"
    );

    // Older forms: the un-prefixed fields are the base currency.
    let prices = format!("/admin/catalog/options/{group}/values/{vid}/prices");
    let r = post(&mut app, &prices, &csrf, &[("price_monthly", "120")]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        stored(&app, group, vid).await,
        vec![(default, m, Decimal::from(120))]
    );

    // An empty field clears, a new one adds; an absent one is left alone.
    let r = post(
        &mut app,
        &prices,
        &csrf,
        &[
            (&format!("price_{d}_quarterly"), "10.5"),
            (&format!("setup_{d}_quarterly"), "2"),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let rows = stored(&app, group, vid).await;
    assert!(rows.contains(&(default, m, Decimal::from(120))), "{rows:?}");
    assert!(
        rows.contains(&(default, BillingCycle::Quarterly, Decimal::new(105, 1))),
        "{rows:?}"
    );
    let r = post(
        &mut app,
        &prices,
        &csrf,
        &[(&format!("price_{d}_quarterly"), "")],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        stored(&app, group, vid).await,
        vec![(default, m, Decimal::from(120))]
    );

    // An invalid amount changes nothing.
    let before = stored(&app, group, vid).await;
    for bad in ["-1", "abc"] {
        let r = post(
            &mut app,
            &prices,
            &csrf,
            &[(&format!("price_{d}_monthly"), bad)],
        )
        .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
        assert_eq!(stored(&app, group, vid).await, before, "{bad} refused");
    }

    app.cleanup().await;
}

#[tokio::test]
async fn option_value_prices_follow_the_exchange_rate() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (default, other) = currencies(&app).await;
    let (product, _group, ram) = product_with_option(&app, default).await;
    let m = BillingCycle::Monthly;
    let priced = value(&app, ram, "opt-priced", 0).await;
    price(&app, priced, default, m, 100).await;
    let zero = value(&app, ram, "opt-zero", 1).await;
    price(&app, zero, default, m, 0).await;
    let unpriced = value(&app, ram, "opt-never-priced", 2).await;

    let quote = |cur: Currency, cycle: BillingCycle, vid: ConfigOptionValueId| {
        let billing = app.state.billing.clone();
        let tenant = app.tenant_id;
        async move {
            let mut item = QuoteItem::product(product, cycle);
            item.config_selections = json!({ ram.to_string(): { "value_id": vid.to_string() } });
            billing
                .quote(
                    tenant,
                    &QuoteRequest {
                        currency: cur,
                        items: vec![item],
                        coupon_code: None,
                        client_id: None,
                        country_code: None,
                        region: None,
                    },
                )
                .await
                .map(|q| q.lines[0].unit_price.normalize())
        }
    };

    // (500 + 100) in the base currency; × 0.04 in the other one.
    assert_eq!(quote(default, m, priced).await.unwrap(), Decimal::from(600));
    assert_eq!(quote(other, m, priced).await.unwrap(), Decimal::from(24));
    // A cycle the value has no price for is free: 5000 × 0.04.
    let a = BillingCycle::Annual;
    assert_eq!(quote(other, a, priced).await.unwrap(), Decimal::from(200));
    // An explicit zero and no price rows at all are free in every currency.
    assert_eq!(quote(other, m, zero).await.unwrap(), Decimal::from(20));
    assert_eq!(quote(other, m, unpriced).await.unwrap(), Decimal::from(20));
    assert_eq!(
        quote(default, m, unpriced).await.unwrap(),
        Decimal::from(500)
    );

    // A new rate (with a margin) applies at once.
    sqlx::query(
        "update currencies set exchange_rate = 0.05, margin_percent = 10
          where tenant_id = $1 and code = $2",
    )
    .bind(app.tenant_id)
    .bind(other)
    .execute(app.pool())
    .await
    .unwrap();
    // 600 × 0.05 × 1.1 = 33
    assert_eq!(quote(other, m, priced).await.unwrap(), Decimal::from(33));

    // The storefront offers every value in the other currency too.
    app.cookies
        .insert("hos_currency".into(), other.as_str().into());
    for path in [
        "/opsiyon-sunucular/opsiyon-vps",
        "/cart/configure/opsiyon-vps",
    ] {
        let res = app.get(path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}: {}", res.body);
        for v in ["opt-priced", "opt-zero", "opt-never-priced"] {
            assert!(res.body.contains(v), "{path}: {v} offered");
        }
    }

    app.cleanup().await;
}
