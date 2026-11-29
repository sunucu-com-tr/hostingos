//! One base currency, every other currency derived from it with the
//! exchange rate (and margin):
//!
//! * the storefront, the cart and the API show converted prices;
//! * an unpaid invoice of a client in another currency follows the rate
//!   until it is paid; the payment fixes it for good; a payment attempt
//!   settles at the amount (rate) it was started with;
//! * clients in the base currency are never touched by a rate;
//! * a failed rate check keeps the last rate and never breaks a page;
//! * the base currency can be switched before the first financial record,
//!   taking over prices entered earlier in the new base currency.
//!
//! The rate source is a [`StaticRates`] bulletin (lira per unit): tests never
//! use the network.

use std::sync::Arc;

use crate::biz_support::{login, owner_with_email, post, staff};
use crate::common::TestApp;
use chrono::Utc;
use hos_billing::fx::StaticRates;
use hos_billing::{CheckoutRequest, SaveIntegration, StartPayment};
use hos_core::domain::{IntegrationCategory, InvoiceStatus, Locale, ProductType};
use hos_core::ids::{ClientId, IntegrationId, InvoiceId, ProductId};
use hos_core::integrations::gateway::PaymentEventKind;
use hos_core::money::{BillingCycle, Currency};
use hos_db::enums::RateSource;
use hos_db::repo::carts::{self, NewCartItem};
use hos_db::repo::catalog::{self, ProductInput};
use hos_db::repo::fx::RateSettings;
use hos_db::repo::{invoices, services};
use hos_payments::mock::{self, MockEvent};
use http::StatusCode;
use rust_decimal::Decimal;
use serde_json::json;

const SECRET: &str = "whsec_fx_test_0123456789abcdef";

pub(crate) fn d(s: &str) -> Decimal {
    s.parse().expect("decimal")
}

/// A test company whose base currency is TRY, with USD following the
/// bulletin (`USD` = `lira_per_usd`, margin `margin`) of the returned source.
pub(crate) async fn fx_app(
    lira_per_usd: &str,
    margin: &str,
) -> Option<(TestApp, Arc<StaticRates>)> {
    let app = TestApp::new().await?;
    let base = hos_db::repo::fx::base_currency(app.pool(), app.tenant_id)
        .await
        .unwrap();
    assert_eq!(base, Currency::TRY, "test companies start with TRY");
    let source = Arc::new(StaticRates::new(&bulletin(lira_per_usd)));
    app.state.billing.set_rate_source(source.clone());
    usd_settings(&app, RateSource::Tcmb, margin, None).await;
    Some((app, source))
}

/// A bulletin: USD at `lira_per_usd`, EUR (also automatic in a new
/// company) at a fixed 45 lira.
pub(crate) fn bulletin(lira_per_usd: &str) -> Vec<(Currency, Decimal)> {
    vec![(Currency::USD, d(lira_per_usd)), (Currency::EUR, d("45"))]
}

async fn usd_settings(app: &TestApp, source: RateSource, margin: &str, manual: Option<&str>) {
    app.state
        .billing
        .set_currency_rate(
            app.tenant_id,
            Currency::USD,
            &RateSettings {
                source,
                margin_percent: d(margin),
                manual_rate: manual.map(d),
            },
        )
        .await
        .expect("rate settings");
}

async fn usd_rate(app: &TestApp) -> catalog::CurrencyRow {
    catalog::get_currency(app.pool(), app.tenant_id, Currency::USD)
        .await
        .unwrap()
        .expect("USD")
}

/// A non-taxable monthly product priced `monthly` (setup `setup`) in TRY.
pub(crate) async fn product(app: &TestApp, slug: &str, monthly: &str, setup: &str) -> ProductId {
    let group = catalog::create_product_group(
        app.pool(),
        app.tenant_id,
        &catalog::ProductGroupInput {
            slug: format!("{slug}-grup"),
            name: "Kur Grubu".into(),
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
    let mut input = ProductInput::new(slug, "Kur Ürünü", ProductType::Other, Some(group.id));
    input.is_taxable = false;
    let p = catalog::create_product(app.pool(), app.tenant_id, &input)
        .await
        .expect("product");
    catalog::set_product_price(
        app.pool(),
        app.tenant_id,
        p.id,
        Currency::TRY,
        BillingCycle::Monthly,
        d(monthly),
        d(setup),
    )
    .await
    .expect("price");
    p.id
}

/// A client account in `currency` with a signed-in-able owner.
pub(crate) async fn client(app: &TestApp, label: &str, currency: Currency) -> (ClientId, String) {
    let email = format!("{label}-{}@client.test", uuid::Uuid::now_v7().simple());
    let (_u, client, email) = owner_with_email(app, label, &email).await;
    sqlx::query("update clients set currency = $3 where tenant_id = $1 and id = $2")
        .bind(app.tenant_id)
        .bind(client)
        .bind(currency)
        .execute(app.pool())
        .await
        .unwrap();
    (client, email)
}

/// Orders `product` monthly for `client` in its currency; the unpaid invoice.
pub(crate) async fn order(
    app: &TestApp,
    client: ClientId,
    currency: Currency,
    product: ProductId,
) -> hos_billing::CheckoutOutcome {
    let cart = carts::create_cart(
        app.pool(),
        app.tenant_id,
        currency,
        None,
        Some(client),
        None,
    )
    .await
    .expect("cart");
    carts::add_item(
        app.pool(),
        app.tenant_id,
        cart.id,
        &NewCartItem::product(product, BillingCycle::Monthly),
    )
    .await
    .expect("item");
    app.state
        .billing
        .checkout(
            app.tenant_id,
            &CheckoutRequest {
                cart_id: cart.id,
                client_id: client,
                user_id: None,
                payment_integration_id: None,
                ip: Some("203.0.113.7".parse().unwrap()),
                user_agent: Some("tests".into()),
                notes: None,
            },
        )
        .await
        .expect("checkout")
}

pub(crate) async fn invoice(app: &TestApp, id: InvoiceId) -> invoices::InvoiceRow {
    invoices::get_invoice(app.pool(), app.tenant_id, id)
        .await
        .unwrap()
        .expect("invoice")
}

pub(crate) async fn gateway(app: &TestApp) -> IntegrationId {
    app.state
        .billing
        .registry()
        .save_integration(
            app.tenant_id,
            &SaveIntegration {
                id: None,
                category: IntegrationCategory::Gateway,
                kind: mock::KIND.to_owned(),
                name: "Kur test".into(),
                config: json!({"default_outcome": "success"}),
                secrets: Some(json!({ "webhook_secret": SECRET })),
                is_active: true,
                sort_order: 0,
            },
        )
        .await
        .expect("gateway")
        .id
}

pub(crate) async fn refresh(app: &TestApp) -> hos_billing::fx::RefreshReport {
    app.state
        .billing
        .refresh_rates(app.tenant_id)
        .await
        .expect("refresh")
}

#[tokio::test]
async fn storefront_cart_and_api_show_derived_prices() {
    // 1 TRY = 1/40 USD = 0.025; +2 % margin → 0.0255.
    let Some((mut app, _source)) = fx_app("40", "2").await else {
        return;
    };
    let rate = usd_rate(&app).await;
    assert_eq!(rate.exchange_rate, d("0.025"));
    assert_eq!(rate.rate_source, RateSource::Tcmb);
    assert!(rate.rate_checked_at.is_some() && rate.rate_error.is_none());
    let pid = product(&app, "kur-vps", "1000", "100").await;

    // Prices are stored in the base currency only.
    let rows = catalog::product_pricing(app.pool(), app.tenant_id, pid)
        .await
        .unwrap();
    assert!(rows.iter().all(|r| r.currency == Currency::TRY), "{rows:?}");
    // …and read in any currency: 1000 × 0.0255 = 25.50, setup 2.55.
    let usd = catalog::product_price(
        &mut app.pool().acquire().await.unwrap(),
        app.tenant_id,
        pid,
        Currency::USD,
        BillingCycle::Monthly,
    )
    .await
    .unwrap()
    .expect("derived price");
    assert_eq!((usd.price, usd.setup_fee), (d("25.50"), d("2.55")));

    // Storefront in USD (guest switch).
    app.cookies.insert("hos_currency".into(), "USD".into());
    let page = app.get("/kur-vps-grup/kur-vps").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let shown = hos_web::i18n::format_money(d("25.50"), Currency::USD, Locale::Tr);
    assert!(page.body.contains(&shown), "{shown} shown");
    // …and in the base currency.
    app.cookies.insert("hos_currency".into(), "TRY".into());
    let page = app.get("/kur-vps-grup/kur-vps").await;
    let shown = hos_web::i18n::format_money(d("1000"), Currency::TRY, Locale::Tr);
    assert!(page.body.contains(&shown), "{shown} shown");

    // A USD quote prices the whole line in the base currency, then converts.
    let quote = app
        .state
        .billing
        .quote(
            app.tenant_id,
            &hos_billing::QuoteRequest {
                currency: Currency::USD,
                items: vec![hos_billing::QuoteItem::product(pid, BillingCycle::Monthly)],
                coupon_code: None,
                client_id: None,
                country_code: None,
                region: None,
            },
        )
        .await
        .expect("quote");
    assert_eq!(quote.currency, Currency::USD);
    assert_eq!(quote.total, d("28.05"), "25.50 + 2.55");
    assert_eq!(quote.fx_rate, Some(d("0.0255")));

    // Public API.
    let api = app.get("/api/v1/catalog?currency=USD").await;
    assert_eq!(api.status, StatusCode::OK, "{}", api.body);
    assert!(api.body.contains("25.5"), "{}", api.body);
    app.cleanup().await;
}

#[tokio::test]
async fn secondary_currency_invoice_follows_the_rate_until_paid() {
    let Some((app, source)) = fx_app("40", "0").await else {
        return;
    };
    let pid = product(&app, "kur-takip", "1000", "0").await;
    let (usd_client, _email) = client(&app, "dolar", Currency::USD).await;
    let out = order(&app, usd_client, Currency::USD, pid).await;
    let inv = invoice(&app, out.invoice_id).await;
    assert_eq!(inv.currency, Currency::USD);
    assert_eq!(inv.base_currency, Some(Currency::TRY));
    assert_eq!(inv.fx_rate, Some(d("0.025")));
    assert_eq!(inv.total, d("25.00"));
    assert!(inv.fx_floating());
    let items = invoices::invoice_items(app.pool(), app.tenant_id, inv.id)
        .await
        .unwrap();
    assert_eq!(items[0].base_unit_price, Some(d("1000")));
    // The service renews from its base price too.
    let svc = services::get_service(app.pool(), app.tenant_id, out.services[0])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(svc.recurring_amount, d("25.00"));
    assert_eq!(svc.base_recurring_amount, Some(d("1000")));

    // The lira weakens: 1 USD = 50 TRY → 20.00 USD.
    source.set(&bulletin("50"));
    let report = refresh(&app).await;
    assert_eq!(report.changed, vec![(Currency::USD, d("0.02"))]);
    assert_eq!(report.invoices_repriced, 1);
    let inv = invoice(&app, inv.id).await;
    assert_eq!((inv.total, inv.balance), (d("20.00"), d("20.00")));
    assert_eq!(inv.fx_rate, Some(d("0.02")));
    let svc = services::get_service(app.pool(), app.tenant_id, svc.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(svc.recurring_amount, d("20.00"));
    // Same bulletin again: nothing changes.
    let report = refresh(&app).await;
    assert!(report.changed.is_empty() && report.invoices_repriced == 0);

    // A 10 % margin applies to open invoices at once: 0.022 → 22.00.
    usd_settings(&app, RateSource::Tcmb, "10", None).await;
    assert_eq!(invoice(&app, inv.id).await.total, d("22.00"));

    // The client starts a payment at 22.00; the rate moves before the
    // gateway answers; the payment settles at the attempt's amount and rate.
    let gw = gateway(&app).await;
    let started = app
        .state
        .billing
        .start_payment(
            app.tenant_id,
            inv.id,
            &StartPayment {
                integration_id: Some(gw),
                ..StartPayment::default()
            },
        )
        .await
        .expect("start payment");
    let attempt_fx: Option<Decimal> = sqlx::query_scalar(
        "select fx_rate from payment_attempts where tenant_id = $1 and invoice_id = $2",
    )
    .bind(app.tenant_id)
    .bind(inv.id)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!(attempt_fx, Some(d("0.022")));
    source.set(&bulletin("40"));
    refresh(&app).await;
    // 0.025 × 1.1 = 0.0275 → 27.50 while the attempt is pending.
    assert_eq!(invoice(&app, inv.id).await.total, d("27.50"));
    let paid = hos_core::money::Money::new(d("22.00"), Currency::USD);
    let event = MockEvent::new(
        PaymentEventKind::Paid,
        format!("mock_{}", started.reference),
        paid,
    )
    .with_reference(&started.reference);
    let req = mock::webhook_request(SECRET.as_bytes(), &event, Utc::now().timestamp());
    app.state
        .billing
        .handle_webhook(app.tenant_id, gw, &req)
        .await
        .expect("webhook");
    let inv = invoice(&app, inv.id).await;
    assert_eq!(inv.status, InvoiceStatus::Paid);
    assert_eq!((inv.total, inv.amount_paid), (d("22.00"), d("22.00")));
    assert_eq!(inv.fx_rate, Some(d("0.022")));
    assert!(inv.fx_locked_at.is_some(), "the payment fixes the rate");

    // From now on the rate never changes it.
    source.set(&bulletin("30"));
    let report = refresh(&app).await;
    assert_eq!(report.invoices_repriced, 0);
    let after = invoice(&app, inv.id).await;
    assert_eq!((after.total, after.fx_rate), (d("22.00"), Some(d("0.022"))));
    app.cleanup().await;
}

#[tokio::test]
async fn manual_payment_and_partial_payment_fix_the_rate() {
    let Some((app, source)) = fx_app("40", "0").await else {
        return;
    };
    let pid = product(&app, "kur-elle", "1000", "0").await;
    let (usd_client, _email) = client(&app, "havale", Currency::USD).await;
    let out = order(&app, usd_client, Currency::USD, pid).await;
    // A partial bank transfer of 10.00 USD fixes the rate of the invoice.
    let rec = app
        .state
        .billing
        .record_manual_payment(
            app.tenant_id,
            &hos_billing::payments::ManualPayment {
                invoice_id: out.invoice_id,
                amount: d("10.00"),
                integration_id: None,
                method: Some("bank_transfer".into()),
                reference: Some("FX-PARTIAL".into()),
                occurred_at: None,
                note: None,
                staff_user_id: None,
            },
        )
        .await
        .expect("manual payment");
    assert!(!rec.invoice_paid);
    let inv = invoice(&app, out.invoice_id).await;
    assert_eq!((inv.total, inv.balance), (d("25.00"), d("15.00")));
    assert!(inv.fx_locked_at.is_some());
    source.set(&bulletin("50"));
    assert_eq!(refresh(&app).await.invoices_repriced, 0);
    let inv = invoice(&app, out.invoice_id).await;
    assert_eq!((inv.total, inv.balance), (d("25.00"), d("15.00")));
    app.cleanup().await;
}

#[tokio::test]
async fn base_currency_client_is_never_touched_by_a_rate() {
    let Some((app, source)) = fx_app("40", "5").await else {
        return;
    };
    let pid = product(&app, "kur-tl", "1000", "0").await;
    let (try_client, _email) = client(&app, "lira", Currency::TRY).await;
    let out = order(&app, try_client, Currency::TRY, pid).await;
    let inv = invoice(&app, out.invoice_id).await;
    assert_eq!(inv.total, d("1000.00"));
    assert_eq!(inv.base_currency, Some(Currency::TRY));
    assert_eq!(inv.fx_rate, Some(Decimal::ONE));
    assert!(!inv.fx_floating());
    source.set(&bulletin("55"));
    let report = refresh(&app).await;
    assert_eq!(report.changed.len(), 1);
    assert_eq!(report.invoices_repriced, 0);
    let after = invoice(&app, inv.id).await;
    assert_eq!((after.total, after.updated_at), (inv.total, inv.updated_at));
    let svc = services::get_service(app.pool(), app.tenant_id, out.services[0])
        .await
        .unwrap()
        .unwrap();
    assert_eq!(svc.recurring_amount, d("1000.00"));
    app.cleanup().await;
}

#[tokio::test]
async fn failed_rate_check_keeps_the_last_rate_and_pages_work() {
    let Some((mut app, source)) = fx_app("40", "0").await else {
        return;
    };
    let pid = product(&app, "kur-hata", "1000", "0").await;
    let (usd_client, email) = client(&app, "hata", Currency::USD).await;
    let out = order(&app, usd_client, Currency::USD, pid).await;

    source.fail("connection refused");
    let report = refresh(&app).await;
    assert_eq!(report.error.as_deref(), Some("connection refused"));
    assert!(report.changed.is_empty());
    let rate = usd_rate(&app).await;
    assert_eq!(rate.exchange_rate, d("0.025"), "last rate kept");
    assert_eq!(rate.rate_error.as_deref(), Some("connection refused"));
    assert!(rate.rate_error_at.is_some());

    // A stale rate: the client's invoice pages try a refresh, fail quietly
    // and show the amount at the last rate.
    sqlx::query(
        "update currencies set rate_checked_at = now() - interval '2 hours', rate_error_at = null
          where tenant_id = $1 and not is_default",
    )
    .bind(app.tenant_id)
    .execute(app.pool())
    .await
    .unwrap();
    login(&mut app, &email).await;
    for path in [
        "/client/invoices".to_owned(),
        format!("/client/invoices/{}", out.invoice_id),
    ] {
        let page = app.get(&path).await;
        assert_eq!(page.status, StatusCode::OK, "{path}: {}", page.body);
    }
    let page = app
        .get(&format!("/client/invoices/{}", out.invoice_id))
        .await;
    let shown = hos_web::i18n::format_money(d("25.00"), Currency::USD, Locale::Tr);
    assert!(page.body.contains(&shown), "{shown}");
    assert!(
        usd_rate(&app).await.rate_error_at.is_some(),
        "the failed view-time check is recorded"
    );
    // Starting a payment works at the last rate too.
    let gw = gateway(&app).await;
    app.state
        .billing
        .start_payment(
            app.tenant_id,
            out.invoice_id,
            &StartPayment {
                integration_id: Some(gw),
                ..StartPayment::default()
            },
        )
        .await
        .expect("payment starts with the last rate");
    assert_eq!(invoice(&app, out.invoice_id).await.total, d("25.00"));

    // Staff see the failure; "update now" reports it without breaking.
    let csrf = staff(&mut app, "owner").await;
    let page = app.get("/admin/billing/currencies").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("connection refused"));
    let r = post(&mut app, "/admin/billing/currencies/refresh", &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    // Back online: the error clears.
    source.set(&bulletin("40"));
    let r = post(&mut app, "/admin/billing/currencies/refresh", &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let rate = usd_rate(&app).await;
    assert!(rate.rate_error.is_none() && rate.rate_checked_at.is_some());
    app.cleanup().await;
}

#[tokio::test]
async fn admin_currency_page_sets_source_margin_and_manual_rate() {
    let Some((mut app, _source)) = fx_app("40", "0").await else {
        return;
    };
    let pid = product(&app, "kur-admin", "1000", "0").await;
    let (usd_client, _email) = client(&app, "yonetim", Currency::USD).await;
    let out = order(&app, usd_client, Currency::USD, pid).await;
    let csrf = staff(&mut app, "owner").await;
    let page = app.get("/admin/billing/currencies").await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(page.body.contains("TCMB"), "rate source shown");
    assert!(page.body.contains("/admin/billing/currencies/refresh"));

    // Manual 0.03 with a 5 % margin: the open USD invoice follows at once.
    let r = post(
        &mut app,
        "/admin/billing/currencies",
        &csrf,
        &[
            ("code", "USD"),
            ("rate_source", "manual"),
            ("exchange_rate", "0.03"),
            ("margin_percent", "5"),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let rate = usd_rate(&app).await;
    assert_eq!(
        (rate.rate_source, rate.exchange_rate, rate.margin_percent),
        (RateSource::Manual, d("0.03"), d("5"))
    );
    // 1000 × 0.03 × 1.05 = 31.50
    assert_eq!(invoice(&app, out.invoice_id).await.total, d("31.50"));

    // A margin outside 0–100 is refused.
    let r = post(
        &mut app,
        "/admin/billing/currencies",
        &csrf,
        &[("code", "USD"), ("margin_percent", "150")],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(usd_rate(&app).await.margin_percent, d("5"));

    // Back to TCMB: checked right away (40 → 0.025, margin kept).
    let r = post(
        &mut app,
        "/admin/billing/currencies",
        &csrf,
        &[
            ("code", "USD"),
            ("rate_source", "tcmb"),
            ("margin_percent", "0"),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let rate = usd_rate(&app).await;
    assert_eq!(
        (rate.rate_source, rate.exchange_rate),
        (RateSource::Tcmb, d("0.025"))
    );
    assert_eq!(invoice(&app, out.invoice_id).await.total, d("25.00"));

    // The base currency has no rate form; price forms show it only.
    let edit = app.get(&format!("/admin/catalog/products/{pid}")).await;
    assert_eq!(edit.status, StatusCode::OK);
    assert!(edit.body.contains("name=\"price_TRY_monthly\""));
    assert!(!edit.body.contains("name=\"price_USD_monthly\""));
    app.cleanup().await;
}

#[tokio::test]
async fn base_currency_switch_keeps_prices_entered_in_the_new_base() {
    // The upgrade path of a company that sold in TRY with USD prices of its
    // own: migration 0054 archived the USD prices; the switch brings them back.
    let Some((app, _source)) = fx_app("40", "0").await else {
        return;
    };
    let with_usd = product(&app, "kur-usd-fiyatli", "1000", "50").await;
    let try_only = product(&app, "kur-tl-fiyatli", "2000", "0").await;
    sqlx::query(
        "insert into currency_price_archive
                (tenant_id, kind, item_id, currency, billing_cycle, price, setup_fee, is_enabled)
         values ($1, 'product', $2, 'USD', 'monthly', 30, 1, true)",
    )
    .bind(app.tenant_id)
    .bind(with_usd)
    .execute(app.pool())
    .await
    .unwrap();
    let billing = &app.state.billing;

    // Dry run: exact counts, nothing changed.
    let dry = billing
        .switch_base_currency(app.tenant_id, Currency::USD, false)
        .await
        .expect("dry run");
    assert!(dry.blockers.is_empty() && !dry.applied);
    assert_eq!((dry.prices_kept, dry.prices_converted), (1, 1));
    assert_eq!(
        hos_db::repo::fx::base_currency(app.pool(), app.tenant_id)
            .await
            .unwrap(),
        Currency::TRY
    );

    let done = billing
        .switch_base_currency(app.tenant_id, Currency::USD, true)
        .await
        .expect("switch");
    assert!(done.applied);
    assert!(
        done.rates.contains(&(Currency::TRY, d("40"))),
        "{:?}",
        done.rates
    );
    assert_eq!(
        hos_db::repo::fx::base_currency(app.pool(), app.tenant_id)
            .await
            .unwrap(),
        Currency::USD
    );
    let price = |p: ProductId| {
        let pool = app.pool().clone();
        let tenant = app.tenant_id;
        async move {
            catalog::product_pricing(&pool, tenant, p)
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.currency, r.price.normalize(), r.setup_fee.normalize()))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(
        price(with_usd).await,
        vec![(Currency::USD, d("30"), d("1"))],
        "the USD prices entered earlier"
    );
    assert_eq!(
        price(try_only).await,
        vec![(Currency::USD, d("50"), d("0"))],
        "2000 TRY converted at 0.025"
    );
    // TRY now follows USD: 30 × 40 = 1200.
    let try_price = catalog::product_price(
        &mut app.pool().acquire().await.unwrap(),
        app.tenant_id,
        with_usd,
        Currency::TRY,
        BillingCycle::Monthly,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(try_price.price, d("1200.00"));
    let try_row = catalog::get_currency(app.pool(), app.tenant_id, Currency::TRY)
        .await
        .unwrap()
        .unwrap();
    assert!(!try_row.is_default);
    assert_eq!(try_row.rate_source, RateSource::Tcmb);

    // Switching back finds the TRY prices again.
    let back = billing
        .switch_base_currency(app.tenant_id, Currency::TRY, true)
        .await
        .expect("switch back");
    assert_eq!((back.prices_kept, back.prices_converted), (2, 0));
    assert_eq!(
        price(try_only).await,
        vec![(Currency::TRY, d("2000"), d("0"))]
    );

    // Once there is a financial record the switch is refused.
    let (usd_client, _email) = client(&app, "engel", Currency::USD).await;
    order(&app, usd_client, Currency::USD, try_only).await;
    let refused = billing
        .switch_base_currency(app.tenant_id, Currency::USD, true)
        .await
        .expect("refusal report");
    assert!(!refused.applied);
    assert!(
        refused
            .blockers
            .iter()
            .any(|(what, n)| *what == "invoices" && *n == 1),
        "{:?}",
        refused.blockers
    );
    assert_eq!(
        hos_db::repo::fx::base_currency(app.pool(), app.tenant_id)
            .await
            .unwrap(),
        Currency::TRY
    );
    app.cleanup().await;
}

#[tokio::test]
async fn admin_switch_is_refused_with_financial_history() {
    let Some((mut app, _source)) = fx_app("40", "0").await else {
        return;
    };
    let pid = product(&app, "kur-gecis", "1000", "0").await;
    let csrf = staff(&mut app, "owner").await;
    // No records yet: the switch goes through (and back).
    let r = post(
        &mut app,
        "/admin/billing/currencies/USD/default",
        &csrf,
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert_eq!(
        hos_db::repo::fx::base_currency(app.pool(), app.tenant_id)
            .await
            .unwrap(),
        Currency::USD
    );
    let r = post(
        &mut app,
        "/admin/billing/currencies/TRY/default",
        &csrf,
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let (c, _email) = client(&app, "gecmis", Currency::TRY).await;
    order(&app, c, Currency::TRY, pid).await;
    let r = post(
        &mut app,
        "/admin/billing/currencies/USD/default",
        &csrf,
        &[],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(
        hos_db::repo::fx::base_currency(app.pool(), app.tenant_id)
            .await
            .unwrap(),
        Currency::TRY,
        "refused"
    );
    app.cleanup().await;
}
