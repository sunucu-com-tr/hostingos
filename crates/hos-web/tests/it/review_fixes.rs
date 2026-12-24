//! Fixes from the payments / currency / reporting review, end to end:
//!
//! * a signed-in client is priced and invoiced in the account currency only;
//!   a guest's shop currency becomes the account currency at sign-up;
//! * the product page edits the package-change (upgrade) list;
//! * add-funds limits are shown and checked in the client's currency;
//! * a bank transfer is one open attempt per invoice with one code (shown to
//!   the client, on the admin invoice and found by the admin search), no
//!   pinned rate, closed by the payment staff record;
//! * invoices of an open combined payment are held at its rate and paid
//!   through it;
//! * without a mail service nobody is promised an e-mail, staff are warned
//!   and can mark an address verified by hand;
//! * the checkout review shows the credit it will use.
//!
//! Rates come from a [`hos_billing::fx::StaticRates`] bulletin: no network.

use crate::biz_support::{PASSWORD, login, owner, post, staff};
use crate::common::TestApp;
use crate::fx::{bulletin, client, d, fx_app, invoice, order, product, refresh};
use hos_billing::SaveIntegration;
use hos_core::domain::{IntegrationCategory, InvoiceStatus, Locale, ProductType};
use hos_core::ids::{IntegrationId, ProductId};
use hos_core::money::{BillingCycle, Currency};
use hos_db::enums::CreditKind;
use hos_db::repo::billing_support::PaymentAttemptRow;
use hos_db::repo::carts::{self, NewCartItem};
use hos_db::repo::catalog::{self, ProductInput};
use hos_db::repo::{identity, payments};
use http::StatusCode;
use serde_json::json;

async fn bank_transfer(app: &TestApp) -> IntegrationId {
    app.state
        .billing
        .registry()
        .save_integration(
            app.tenant_id,
            &SaveIntegration {
                id: None,
                category: IntegrationCategory::Gateway,
                kind: "bank_transfer".to_owned(),
                name: "Havale / EFT".into(),
                config: json!({
                    "account_holder": "Deneme Barındırma Ltd. Şti.",
                    "accounts": "Garanti BBVA | TR33 0006 1005 1978 6457 8413 26 | TRY\n\
                                 Wise | GB82 WEST 1234 5698 7654 32 | USD",
                }),
                secrets: None,
                is_active: true,
                sort_order: 0,
            },
        )
        .await
        .expect("bank transfer")
        .id
}

async fn attempts(app: &TestApp, invoice: hos_core::ids::InvoiceId) -> Vec<PaymentAttemptRow> {
    sqlx::query_as("select * from payment_attempts where tenant_id = $1 and invoice_id = $2")
        .bind(app.tenant_id)
        .bind(invoice)
        .fetch_all(app.pool())
        .await
        .unwrap()
}

/// Follows a redirect and returns the page (with its flash messages).
async fn follow(app: &mut TestApp, r: &crate::common::Res) -> crate::common::Res {
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let to = r.location().to_owned();
    app.get(&to).await
}

#[tokio::test]
async fn account_currency_rules_cart_checkout_and_sign_up() {
    let Some((mut app, _source)) = fx_app("40", "0").await else {
        return;
    };
    let pid = product(&app, "hesap-pb", "1000", "0").await;

    // A guest shopping in USD signs up: the account is in USD.
    app.cookies.insert("hos_currency".into(), "USD".into());
    let email = format!("kayit-{}@client.test", app.slug);
    let token = app.get("/auth/register").await.csrf();
    let r = app
        .post(
            "/auth/register",
            &[
                ("csrf_token", &token),
                ("first_name", "Kur"),
                ("last_name", "Müşteri"),
                ("email", &email),
                ("password", PASSWORD),
                ("terms", "1"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let currency: Currency =
        sqlx::query_scalar("select currency from clients where tenant_id = $1 and email = $2")
            .bind(app.tenant_id)
            .bind(&email)
            .fetch_one(app.pool())
            .await
            .unwrap();
    assert_eq!(currency, Currency::USD);

    // A signed-in TRY client: the header choice does not touch the cart.
    let (_u, cid, email) = owner(&app, "hesap").await;
    login(&mut app, &email).await;
    app.cookies.insert("hos_currency".into(), "USD".into());
    let page = app.get("/cart").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let csrf = page.csrf();
    let r = post(
        &mut app,
        "/cart/add",
        &csrf,
        &[("product", "hesap-pb"), ("cycle", "monthly")],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = post(&mut app, "/cart/currency", &csrf, &[("currency", "USD")]).await;
    let page = follow(&mut app, &r).await;
    assert!(
        page.body.contains("hesap para biriminizle (TRY)"),
        "the switch is refused with a reason"
    );
    let carts: Vec<Currency> =
        sqlx::query_scalar("select currency from carts where tenant_id = $1 and client_id = $2")
            .bind(app.tenant_id)
            .bind(cid)
            .fetch_all(app.pool())
            .await
            .unwrap();
    assert!(!carts.is_empty());
    assert!(carts.iter().all(|c| *c == Currency::TRY), "{carts:?}");

    // A cart in another currency cannot be checked out for the client.
    let cart = carts::create_cart(
        app.pool(),
        app.tenant_id,
        Currency::USD,
        None,
        Some(cid),
        None,
    )
    .await
    .unwrap();
    carts::add_item(
        app.pool(),
        app.tenant_id,
        cart.id,
        &NewCartItem::product(pid, BillingCycle::Monthly),
    )
    .await
    .unwrap();
    let res = app
        .state
        .billing
        .checkout(
            app.tenant_id,
            &hos_billing::CheckoutRequest {
                cart_id: cart.id,
                client_id: cid,
                user_id: None,
                payment_integration_id: None,
                ip: None,
                user_agent: None,
                notes: None,
            },
        )
        .await;
    assert!(res.is_err(), "USD cart for a TRY account");
    app.cleanup().await;
}

async fn plain_product(app: &TestApp, slug: &str, kind: ProductType) -> ProductId {
    catalog::create_product(
        app.pool(),
        app.tenant_id,
        &ProductInput::new(slug, &format!("Paket {slug}"), kind, None),
    )
    .await
    .expect("product")
    .id
}

#[tokio::test]
async fn product_page_edits_the_upgrade_list() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let a = plain_product(&app, "paket-a", ProductType::Other).await;
    let b = plain_product(&app, "paket-b", ProductType::Other).await;
    let other_kind = plain_product(&app, "paket-c", ProductType::SharedHosting).await;
    let csrf = staff(&mut app, "owner").await;
    let path = format!("/admin/catalog/products/{a}");
    let page = app.get(&path).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Paket değişiklikleri"));
    assert!(
        page.body
            .contains(&format!("name=\"upgrade_products\" value=\"{b}\""))
    );
    assert!(
        !page
            .body
            .contains(&format!("name=\"upgrade_products\" value=\"{other_kind}\"")),
        "only products of the same type"
    );
    let self_id = a.to_string();
    let b_id = b.to_string();
    let foreign = uuid::Uuid::now_v7().to_string();
    let r = post(
        &mut app,
        &format!("{path}/extras"),
        &csrf,
        &[
            ("stock_quantity", "0"),
            ("upgrade_products", &b_id),
            ("upgrade_products", &self_id),
            ("upgrade_products", &foreign),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let saved = catalog::get_product(app.pool(), app.tenant_id, a)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.upgrade_product_ids,
        vec![b],
        "self and unknown ids dropped"
    );
    let page = app.get(&path).await;
    assert!(
        page.body
            .contains(&format!("name=\"upgrade_products\" value=\"{b}\" checked")),
        "saved choice is ticked"
    );
    app.cleanup().await;
}

#[tokio::test]
async fn top_up_limits_are_in_the_client_currency() {
    let Some((mut app, _source)) = fx_app("40", "0").await else {
        return;
    };
    // Base-currency limits: 100 – 2000 TRY = 2.50 – 50.00 USD.
    app.setting("billing.add_funds_min", json!("100")).await;
    app.setting("billing.add_funds_max", json!("2000")).await;
    // Top-ups are offered when a gateway takes the currency.
    crate::fx::gateway(&app).await;
    let (cid, email) = client(&app, "yukleme", Currency::USD).await;
    login(&mut app, &email).await;
    let page = app.get("/client/billing").await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    let min = hos_web::i18n::format_money(d("2.50"), Currency::USD, Locale::Tr);
    let max = hos_web::i18n::format_money(d("50.00"), Currency::USD, Locale::Tr);
    assert!(page.body.contains(&min), "{min} shown");
    assert!(page.body.contains(&max), "{max} shown");
    let csrf = page.csrf();
    let r = post(
        &mut app,
        "/client/billing/funds",
        &csrf,
        &[("amount", "2,49")],
    )
    .await;
    let page = follow(&mut app, &r).await;
    assert!(page.body.contains("Yükleme tutarı"), "localized refusal");
    assert!(page.body.contains(&min) && page.body.contains(&max));
    // Exactly the minimum shown is accepted.
    let r = post(
        &mut app,
        "/client/billing/funds",
        &csrf,
        &[("amount", "2,50")],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    assert!(
        r.location().starts_with("/client/invoices/"),
        "{}",
        r.location()
    );
    let top_up: rust_decimal::Decimal = sqlx::query_scalar(
        "select total from invoices where tenant_id = $1 and client_id = $2 and currency = 'USD'",
    )
    .bind(app.tenant_id)
    .bind(cid)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!(top_up, d("2.50"));
    app.cleanup().await;
}

#[tokio::test]
async fn bank_transfer_is_one_code_without_a_pinned_rate() {
    let Some((mut app, source)) = fx_app("40", "0").await else {
        return;
    };
    let bt = bank_transfer(&app).await;
    let pid = product(&app, "havale-kur", "1000", "0").await;
    let (cid, email) = client(&app, "havale", Currency::USD).await;
    let inv = order(&app, cid, Currency::USD, pid).await.invoice_id;
    login(&mut app, &email).await;
    let path = format!("/client/invoices/{inv}");
    let csrf = app.get(&path).await.csrf();
    let method = bt.to_string();
    let mut bodies = Vec::new();
    for _ in 0..2 {
        let r = post(
            &mut app,
            &format!("{path}/pay"),
            &csrf,
            &[("method", &method)],
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        bodies.push(r.body);
    }
    // Showing the details again reuses the one open attempt.
    let rows = attempts(&app, inv).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let attempt = &rows[0];
    assert!(attempt.offline && attempt.fx_rate.is_none());
    let code = attempt.gateway_ref.clone().expect("transfer code");
    assert!(code.starts_with("HOS"), "{code}");
    let amount = hos_core::money::format_money(
        &hos_core::money::Money::new(d("25.00"), Currency::USD),
        Locale::Tr,
    );
    for body in &bodies {
        assert!(body.contains(&code), "the code is shown");
        assert!(!body.contains(&attempt.reference), "one reference only");
        assert!(body.contains(&amount), "{amount}: formatted as money");
        assert!(!body.contains("25.000000"), "no raw amounts");
    }

    // Staff find the invoice by the code.
    staff(&mut app, "owner").await;
    let admin = app.get(&format!("/admin/invoices/{inv}")).await;
    assert_eq!(admin.status, StatusCode::OK);
    assert!(admin.body.contains(&code));
    let found = app.get(&format!("/admin/search?q={code}")).await;
    assert_eq!(found.status, StatusCode::OK, "{}", found.body);
    assert!(
        found.body.contains(&format!("/admin/invoices/{inv}")),
        "search finds it"
    );

    // No rate is pinned: the invoice follows the rate until staff record the
    // transfer, which fixes it and closes the attempt.
    source.set(&bulletin("50"));
    refresh(&app).await;
    assert_eq!(invoice(&app, inv).await.total, d("20.00"));
    let rec = app
        .state
        .billing
        .record_manual_payment(
            app.tenant_id,
            &hos_billing::payments::ManualPayment {
                invoice_id: inv,
                amount: d("20.00"),
                integration_id: Some(bt),
                method: None,
                reference: Some(code.clone()),
                occurred_at: None,
                note: None,
                staff_user_id: None,
            },
        )
        .await
        .expect("manual payment");
    assert!(rec.invoice_paid);
    let row = invoice(&app, inv).await;
    assert_eq!(row.status, InvoiceStatus::Paid);
    assert!(row.fx_locked_at.is_some());
    let rows = attempts(&app, inv).await;
    assert_eq!(rows[0].status, "succeeded");
    app.cleanup().await;
}

#[tokio::test]
async fn combined_payment_holds_its_invoices() {
    let Some((mut app, source)) = fx_app("40", "0").await else {
        return;
    };
    let pid = product(&app, "toplu-kur", "1000", "0").await;
    let (cid, email) = client(&app, "toplu", Currency::USD).await;
    let a = order(&app, cid, Currency::USD, pid).await.invoice_id;
    let b = order(&app, cid, Currency::USD, pid).await.invoice_id;
    let combined = app
        .state
        .billing
        .create_mass_payment(app.tenant_id, cid, &[a, b])
        .await
        .expect("combined payment");
    assert_eq!(combined.total, d("50.00"));
    // A new rate does not move the invoices the combined one pays.
    source.set(&bulletin("50"));
    refresh(&app).await;
    assert_eq!(invoice(&app, a).await.total, d("25.00"));
    assert_eq!(invoice(&app, b).await.total, d("25.00"));
    // The client pays them through the combined invoice.
    login(&mut app, &email).await;
    let page = app.get(&format!("/client/invoices/{a}")).await;
    assert_eq!(page.status, StatusCode::OK);
    let combined_path = format!("/client/invoices/{}", combined.id);
    assert!(
        page.body.contains(&combined_path),
        "links the combined invoice"
    );
    let csrf = page.csrf();
    let r = post(
        &mut app,
        &format!("/client/invoices/{a}/pay"),
        &csrf,
        &[("method", "credit")],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    assert_eq!(r.location(), combined_path);
    app.cleanup().await;
}

#[tokio::test]
async fn without_mail_nobody_is_promised_an_email() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    // Sign-up (verification required by default) with no mail service.
    let email = format!("postasiz-{}@client.test", app.slug);
    let token = app.get("/auth/register").await.csrf();
    let r = app
        .post(
            "/auth/register",
            &[
                ("csrf_token", &token),
                ("first_name", "Posta"),
                ("last_name", "Yok"),
                ("email", &email),
                ("password", PASSWORD),
                ("terms", "1"),
            ],
        )
        .await;
    assert_eq!(r.location(), "/auth/verify");
    let page = follow(&mut app, &r).await;
    assert!(
        page.body.contains("Şu anda e-posta gönderemiyoruz"),
        "{}",
        page.body
    );
    assert!(!page.body.contains("E-postanızı kontrol edin"));

    // Staff see the warning and can confirm the address by hand.
    let csrf = staff(&mut app, "owner").await;
    let dash = app.get("/admin").await;
    assert!(dash.body.contains("data-testid=\"mail-off\""));
    let user = identity::user_by_email(app.pool(), app.tenant_id, &email)
        .await
        .unwrap()
        .expect("user");
    assert!(user.email_verified_at.is_none());
    let cid: hos_core::ids::ClientId =
        sqlx::query_scalar("select id from clients where tenant_id = $1 and email = $2")
            .bind(app.tenant_id)
            .bind(&email)
            .fetch_one(app.pool())
            .await
            .unwrap();
    let page = app.get(&format!("/admin/clients/{cid}")).await;
    let action = format!("/admin/clients/{cid}/logins/{}/verify-email", user.id);
    assert!(page.body.contains(&action));
    let r = post(&mut app, &action, &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let user = identity::user_by_email(app.pool(), app.tenant_id, &email)
        .await
        .unwrap()
        .unwrap();
    assert!(user.email_verified_at.is_some());
    let audited: i64 = sqlx::query_scalar(
        "select count(*) from audit_log where tenant_id = $1 and action = 'client.email_verified'",
    )
    .bind(app.tenant_id)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!(audited, 1);

    // Staff can mail a reset link; they never set or see the password.
    let reset = format!("/admin/clients/{cid}/logins/{}/password-reset", user.id);
    let page = app.get(&format!("/admin/clients/{cid}")).await;
    assert!(page.body.contains(&reset));
    let r = post(&mut app, &reset, &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let (tokens, audited): (i64, i64) = sqlx::query_as(
        "select (select count(*) from password_resets where tenant_id = $1 and user_id = $2),
                (select count(*) from audit_log where tenant_id = $1
                  and action = 'client.password_reset_sent')",
    )
    .bind(app.tenant_id)
    .bind(user.id)
    .fetch_one(app.pool())
    .await
    .unwrap();
    assert_eq!((tokens, audited), (1, 1));
    let other = format!(
        "/admin/clients/{cid}/logins/{}/password-reset",
        uuid::Uuid::now_v7()
    );
    let r = post(&mut app, &other, &csrf, &[]).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    app.cleanup().await;
}

#[tokio::test]
async fn checkout_review_shows_the_credit_it_uses() {
    let Some((mut app, _source)) = fx_app("40", "0").await else {
        return;
    };
    product(&app, "bakiye-kur", "100", "0").await;
    let (_u, cid, email) = owner(&app, "bakiye").await;
    let mut conn = app.pool().acquire().await.unwrap();
    payments::adjust_credit(
        &mut conn,
        app.tenant_id,
        cid,
        d("30"),
        Currency::TRY,
        CreditKind::Manual,
        "Deneme bakiyesi",
        None,
    )
    .await
    .unwrap();
    drop(conn);
    login(&mut app, &email).await;
    let csrf = app.get("/cart").await.csrf();
    let r = post(
        &mut app,
        "/cart/add",
        &csrf,
        &[("product", "bakiye-kur"), ("cycle", "monthly")],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let token = app.get("/checkout").await.csrf();
    let r = app
        .post(
            "/checkout/details",
            &[
                ("csrf_token", &token),
                ("kind", "individual"),
                ("first_name", "Deneme"),
                ("last_name", "Müşteri"),
                ("phone", "+90 532 000 00 00"),
                ("address_line1", "Örnek Mah. 1. Sok. No:1"),
                ("city", "İstanbul"),
                ("postal_code", "34000"),
                ("country_code", "TR"),
            ],
        )
        .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let review = app.get("/checkout/review").await;
    assert_eq!(review.status, StatusCode::OK, "{}", review.body);
    let used = hos_web::i18n::format_money(d("30"), Currency::TRY, Locale::Tr);
    let rest = hos_web::i18n::format_money(d("70"), Currency::TRY, Locale::Tr);
    assert!(
        review.body.contains(&format!(
            "Hesap bakiyenizden {used} bu siparişe otomatik olarak uygulanacak. Kalan ödenecek tutar: {rest}."
        )),
        "{}",
        review.body
    );
    app.cleanup().await;
}
