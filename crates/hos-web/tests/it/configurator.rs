//! The order configurator (`/cart/configure/{slug}`):
//!
//! * billing-period cards say how much a longer period saves against paying
//!   monthly, and only when it is cheaper;
//! * the plan picker lists the other orderable plans of the group, keeps the
//!   chosen period, and a plan switch keeps the choices carried in the link;
//! * option tiles, the live summary and the invoice agree to the cent in a
//!   currency derived from the base one (each part converted on its own);
//! * the form is a plain POST that works without JavaScript;
//! * the admin sets an option's help text, icon, unit and quantity bounds,
//!   and a value's help text, and the storefront shows them.

use crate::biz_support::{post, staff};
use crate::common::TestApp;
use hos_billing::CheckoutRequest;
use hos_core::domain::{Locale, ProductType};
use hos_core::ids::{CartId, ConfigOptionGroupId, ConfigOptionId, ProductId};
use hos_core::money::{BillingCycle, Currency};
use hos_db::enums::ConfigOptionType;
use hos_db::ids::ConfigOptionValueId;
use hos_db::repo::{admin, catalog, invoices};
use hos_web::i18n::format_money;
use http::StatusCode;
use rust_decimal::Decimal;
use serde_json::json;

fn d(s: &str) -> Decimal {
    s.parse().expect("decimal")
}

/// A second active currency at 0.0263 per unit of the base currency.
async fn other_currency(app: &TestApp) -> Currency {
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
            exchange_rate: d("0.0263"),
            is_default: false,
            sort_order: 5,
        },
    )
    .await
    .expect("currency");
    admin::set_currency_active(app.pool(), app.tenant_id, other, true)
        .await
        .expect("active");
    other
}

struct Fixture {
    group: ConfigOptionGroupId,
    region: ConfigOptionId,
    region_a: ConfigOptionValueId,
    region_b: ConfigOptionValueId,
    ips: ConfigOptionId,
    ip: ConfigOptionValueId,
    backup: ConfigOptionId,
    backup_yes: ConfigOptionValueId,
}

async fn product(
    app: &TestApp,
    group: hos_core::ids::ProductGroupId,
    slug: &str,
    name: &str,
    prices: &[(BillingCycle, &str)],
) -> ProductId {
    let mut input = catalog::ProductInput::new(slug, name, ProductType::Vps, Some(group));
    input.is_taxable = false;
    input.features = json!([format!("{name} çekirdek"), "NVMe disk"]);
    let p = catalog::create_product(app.pool(), app.tenant_id, &input)
        .await
        .expect("product");
    for (cycle, price) in prices {
        catalog::set_product_price(
            app.pool(),
            app.tenant_id,
            p.id,
            Currency::TRY,
            *cycle,
            d(price),
            Decimal::ZERO,
        )
        .await
        .expect("price");
    }
    p.id
}

async fn value(
    app: &TestApp,
    option: ConfigOptionId,
    label: &str,
    sort: i32,
    monthly: Option<&str>,
) -> ConfigOptionValueId {
    let id = catalog::create_config_option_value(
        app.pool(),
        app.tenant_id,
        option,
        label,
        label,
        &json!({}),
        sort,
    )
    .await
    .expect("value");
    if let Some(p) = monthly {
        catalog::set_config_option_price(
            app.pool(),
            app.tenant_id,
            id,
            Currency::TRY,
            BillingCycle::Monthly,
            d(p),
            Decimal::ZERO,
        )
        .await
        .expect("option price");
    }
    id
}

async fn option(
    app: &TestApp,
    group: ConfigOptionGroupId,
    name: &str,
    kind: ConfigOptionType,
    sort: i32,
) -> ConfigOptionId {
    catalog::create_config_option(
        app.pool(),
        app.tenant_id,
        group,
        name,
        kind,
        None,
        &json!({}),
        sort,
    )
    .await
    .expect("option")
}

/// Group `yap-sunucular` with `yap-orta` (500 monthly, 1450 quarterly,
/// 5100 annually), `yap-kucuk` (300 monthly, 3000 annually) and a plan of
/// another group; options shared by both plans: a region (A free, B 100),
/// extra IPs (38.50 each, up to 8) and a backup toggle (63).
async fn fixture(app: &TestApp) -> Fixture {
    let mut groups = Vec::new();
    for slug in ["yap-sunucular", "yap-baska"] {
        groups.push(
            catalog::create_product_group(
                app.pool(),
                app.tenant_id,
                &catalog::ProductGroupInput {
                    slug: slug.into(),
                    name: slug.into(),
                    tagline: None,
                    description: None,
                    translations: json!({}),
                    icon: None,
                    is_hidden: false,
                    sort_order: 0,
                },
            )
            .await
            .expect("group")
            .id,
        );
    }
    let (m, q, a) = (
        BillingCycle::Monthly,
        BillingCycle::Quarterly,
        BillingCycle::Annual,
    );
    let small = product(
        app,
        groups[0],
        "yap-kucuk",
        "Küçük",
        &[(m, "300"), (a, "3000")],
    )
    .await;
    let medium = product(
        app,
        groups[0],
        "yap-orta",
        "Orta",
        &[(m, "500"), (q, "1450"), (a, "5100")],
    )
    .await;
    product(app, groups[1], "yap-baska", "Başka", &[(m, "100")]).await;

    let group =
        catalog::create_config_option_group(app.pool(), app.tenant_id, "Yapılandırma", None)
            .await
            .expect("option group");
    for p in [small, medium] {
        catalog::attach_config_group(app.pool(), app.tenant_id, group, p)
            .await
            .expect("attach");
    }
    let region = option(app, group, "Bölge", ConfigOptionType::Dropdown, 0).await;
    let region_a = value(app, region, "Bölge A", 0, None).await;
    let region_b = value(app, region, "Bölge B", 1, Some("100")).await;
    let ips = option(app, group, "Ek IP", ConfigOptionType::Quantity, 1).await;
    let ip = value(app, ips, "IP", 0, Some("38.50")).await;
    catalog::update_config_option(
        app.pool(),
        app.tenant_id,
        ips,
        &catalog::ConfigOptionDetails {
            name: "Ek IP".into(),
            description: None,
            icon: None,
            unit: Some("IP".into()),
            min_quantity: 0,
            max_quantity: 8,
            sort_order: 1,
        },
    )
    .await
    .expect("bounds");
    let backup = option(app, group, "Yedekleme", ConfigOptionType::YesNo, 2).await;
    let backup_yes = value(app, backup, "Evet", 0, Some("63")).await;
    Fixture {
        group,
        region,
        region_a,
        region_b,
        ips,
        ip,
        backup,
        backup_yes,
    }
}

fn count(body: &str, needle: &str) -> usize {
    body.matches(needle).count()
}

#[tokio::test]
async fn periods_show_savings_and_plans_switch_within_the_group() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let f = fixture(&app).await;

    let res = app.get("/cart/configure/yap-orta?cycle=annual").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let body = &res.body;
    // 1450 against 3 × 500: 3.3 % (rounded down); 5100 against 12 × 500: 15 %.
    // Monthly itself has no badge.
    assert!(body.contains("%3 tasarruf"), "quarterly saving");
    assert!(body.contains("%15 tasarruf"), "annual saving");
    assert_eq!(count(body, "class=\"cyc__save\""), 2, "badges");
    assert!(
        body.contains("name=\"cycle\" value=\"annual\" checked"),
        "the period from the link is chosen"
    );

    // The plan picker: both plans of the group, the current one marked,
    // links keeping the chosen period; a plan of another group is not there.
    assert!(
        body.contains("/cart/configure/yap-kucuk?cycle=annual"),
        "sibling plan"
    );
    assert!(
        body.contains("/cart/configure/yap-orta?cycle=annual"),
        "current plan"
    );
    assert_eq!(count(body, "class=\"plan-opt is-current\""), 1);
    assert_eq!(count(body, "class=\"plan-opt\""), 1, "one other plan");
    assert!(!body.contains("/cart/configure/yap-baska"), "other group");
    assert!(
        body.contains("Küçük çekirdek"),
        "plan specs from the features"
    );
    // Every period's price is rendered (CSS shows the chosen one), so the
    // page does not move when the period changes.
    for cycle in ["monthly", "quarterly", "annual"] {
        assert!(
            body.contains(&format!("data-cy=\"{cycle}\"")),
            "{cycle} variant"
        );
    }
    // The small plan has no quarterly price: its card says so.
    assert!(
        body.contains("Bu dönem için sunulmuyor"),
        "unavailable period marked"
    );

    // A plan switch carries the choices made so far.
    let res = app
        .get(&format!(
            "/cart/configure/yap-kucuk?cycle=annual&opt_{}={}&qty_{}=3&opt_{}={}",
            f.region, f.region_b, f.ips, f.backup, f.backup_yes
        ))
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let body = &res.body;
    assert!(
        body.contains(&format!("value=\"{}\" checked", f.region_b)),
        "region kept"
    );
    assert!(!body.contains(&format!("value=\"{}\" checked", f.region_a)));
    assert!(body.contains(&format!("name=\"qty_{}\"", f.ips)));
    assert!(body.contains("max=\"8\""), "quantity bound");
    assert!(body.contains("value=\"3\""), "quantity kept");
    assert!(
        body.contains(&format!("value=\"{}\" checked", f.backup_yes)),
        "toggle kept"
    );
    assert!(body.contains("name=\"cycle\" value=\"annual\" checked"));
    // The small plan has two periods: only the annual one is cheaper.
    assert_eq!(count(body, "class=\"cyc__save\""), 1);

    // A quantity above the bound is clamped, a period the plan lacks falls
    // back to one it has.
    let res = app
        .get(&format!(
            "/cart/configure/yap-kucuk?cycle=quarterly&qty_{}=50",
            f.ips
        ))
        .await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(!res.body.contains("value=\"50\""), "clamped");
    assert!(
        !res.body.contains("value=\"quarterly\""),
        "no quarterly card"
    );

    // The group page: an order button per period, straight into the
    // configurator with that period; the page's own links and SEO stay.
    let res = app.get("/yap-sunucular").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    for href in [
        "/cart/configure/yap-orta?cycle=monthly",
        "/cart/configure/yap-orta?cycle=annual",
        "/cart/configure/yap-kucuk?cycle=annual",
    ] {
        assert!(res.body.contains(href), "{href}");
    }
    assert!(
        res.body.contains("href=\"/yap-sunucular/yap-orta\""),
        "details link kept"
    );
    assert!(res.body.contains("rel=\"canonical\""));
    assert!(!res.json_ld().is_empty(), "structured data kept");

    app.cleanup().await;
}

#[tokio::test]
async fn option_prices_in_another_currency_match_the_invoice() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let other = other_currency(&app).await;
    let f = fixture(&app).await;
    app.cookies
        .insert("hos_currency".into(), other.as_str().into());
    let money = |s: &str| format_money(d(s), other, Locale::Tr);

    // Tiles: each value's monthly price converted on its own.
    // 500 × 0.0263 = 13.15; 100 → 2.63; 38.50 → 1.01 per IP; 63 → 1.66.
    let res = app.get("/cart/configure/yap-orta?cycle=monthly").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    for (what, amount) in [
        ("plan", "13.15"),
        ("region B", "2.63"),
        ("IP", "1.01"),
        ("backup", "1.66"),
    ] {
        assert!(
            res.body.contains(&money(amount)),
            "{what}: {} shown",
            money(amount)
        );
    }
    assert!(res.body.contains("Dahil"), "the free value says included");

    // The live summary for region B, 3 IPs and the backup: three IPs are
    // 115.50 × 0.0263 = 3.04 (not 3 × 1.01); the total is the sum of the
    // lines, 20.48 — converting 778.50 at once would give 20.47.
    let selections = format!(
        "cycle=monthly&hostname=vps1.example.com&opt_{}={}&qty_{}=3&opt_{}={}",
        f.region, f.region_b, f.ips, f.backup, f.backup_yes
    );
    let live = app
        .get(&format!("/cart/configure/yap-orta/quote?{selections}"))
        .await;
    assert_eq!(live.status, StatusCode::OK, "{}", live.body);
    for amount in ["13.15", "2.63", "3.04", "1.66", "20.48"] {
        assert!(
            live.body.contains(&money(amount)),
            "summary: {} listed",
            money(amount)
        );
    }
    assert!(
        live.body.contains("hx-swap-oob"),
        "the phone bar total is updated too"
    );
    assert_ne!(
        (d("778.50") * d("0.0263")).round_dp(2),
        d("20.48"),
        "the parts are converted one by one"
    );

    // Without JavaScript: the form posts. A missing hostname re-renders the
    // page with the choices kept.
    let page = app.get("/cart/configure/yap-orta?cycle=monthly").await;
    let token = page.csrf();
    let region = format!("opt_{}", f.region);
    let qty = format!("qty_{}", f.ips);
    let backup = format!("opt_{}", f.backup);
    let (rb, by) = (f.region_b.to_string(), f.backup_yes.to_string());
    let mut fields = vec![
        ("csrf_token", token.as_str()),
        ("cycle", "monthly"),
        (region.as_str(), rb.as_str()),
        (qty.as_str(), "3"),
        (backup.as_str(), by.as_str()),
    ];
    let res = app.post("/cart/configure/yap-orta", &fields).await;
    assert_eq!(res.status, StatusCode::UNPROCESSABLE_ENTITY, "{}", res.body);
    assert!(
        res.body.contains(&format!("value=\"{rb}\" checked")),
        "choice kept"
    );
    fields.push(("hostname", "vps1.example.com"));
    let res = app.post("/cart/configure/yap-orta", &fields).await;
    assert_eq!(res.status, StatusCode::SEE_OTHER, "{}", res.body);
    assert!(res.location().ends_with("/cart"), "{}", res.location());

    // The cart lists the chosen options by name.
    let cart = app.get("/cart").await;
    assert_eq!(cart.status, StatusCode::OK);
    for text in ["Bölge B", "Yedekleme", "3 IP", &money("20.48")] {
        assert!(cart.body.contains(text), "cart shows {text}");
    }

    // The invoice charges exactly the summary's total.
    let cart_id: uuid::Uuid = sqlx::query_scalar(
        "select id from carts where tenant_id = $1 and currency = $2
          order by created_at desc limit 1",
    )
    .bind(app.tenant_id)
    .bind(other)
    .fetch_one(app.pool())
    .await
    .expect("cart");
    let (client, _email) = crate::fx::client(&app, "yapilandirma", other).await;
    let out = app
        .state
        .billing
        .checkout(
            app.tenant_id,
            &CheckoutRequest {
                cart_id: CartId::from(cart_id),
                client_id: client,
                user_id: None,
                payment_integration_id: None,
                ip: Some("203.0.113.9".parse().unwrap()),
                user_agent: Some("tests".into()),
                notes: None,
            },
        )
        .await
        .expect("checkout");
    let inv = invoices::get_invoice(app.pool(), app.tenant_id, out.invoice_id)
        .await
        .unwrap()
        .expect("invoice");
    assert_eq!(inv.currency, other);
    assert_eq!(inv.total, d("20.48"), "invoice = summary");
    let items = invoices::invoice_items(app.pool(), app.tenant_id, out.invoice_id)
        .await
        .unwrap();
    let charged: Decimal = items.iter().map(|i| i.amount).sum();
    assert_eq!(charged, d("20.48"), "{items:?}");

    app.cleanup().await;
}

#[tokio::test]
async fn admin_sets_option_help_icon_and_bounds() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let f = fixture(&app).await;
    let csrf = staff(&mut app, "owner").await;
    let page = format!("/admin/catalog/options/{}", f.group);
    let (ips, region) = (f.ips, f.region);

    let r = post(
        &mut app,
        &format!("{page}/options/{ips}"),
        &csrf,
        &[
            ("name", "Ek IPv4"),
            ("description", "Sunucuya eklenen genel IPv4 adresleri."),
            ("icon", "globe"),
            ("unit", "adres"),
            ("min_quantity", "1"),
            ("max_quantity", "4"),
            ("sort_order", "3"),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let r = post(
        &mut app,
        &format!("{page}/values/{}", f.region_b),
        &csrf,
        &[
            ("label", "Bölge B"),
            ("value", "bolge-b"),
            ("description", "Avrupa'ya yakın"),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);

    // Refused: an icon name with other characters, bounds the wrong way.
    for fields in [
        vec![("name", "Bölge"), ("icon", "Harita Pin!")],
        vec![
            ("name", "Bölge"),
            ("min_quantity", "5"),
            ("max_quantity", "2"),
        ],
    ] {
        let r = post(
            &mut app,
            &format!("{page}/options/{region}"),
            &csrf,
            &fields,
        )
        .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER);
    }
    let rows = admin::group_option_values(app.pool(), app.tenant_id, f.group, Currency::TRY)
        .await
        .unwrap();
    let ip_row = rows.iter().find(|r| r.option_id == ips).expect("ip option");
    assert_eq!(ip_row.option_icon.as_deref(), Some("globe"));
    assert_eq!(ip_row.unit.as_deref(), Some("adres"));
    assert_eq!((ip_row.min_quantity, ip_row.max_quantity), (1, 4));
    let region_row = rows.iter().find(|r| r.option_id == region).expect("region");
    assert_eq!(region_row.option_icon, None, "invalid icon refused");
    let b = rows
        .iter()
        .find(|r| r.value_id == Some(f.region_b))
        .expect("value");
    assert_eq!(b.value_description.as_deref(), Some("Avrupa'ya yakın"));

    // The admin page shows the new fields.
    let res = app.get(&page).await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(res.body.contains("Sunucuya eklenen genel IPv4 adresleri."));

    // The storefront: help texts, the unit and the bounds.
    let res = app.get("/cart/configure/yap-orta?cycle=monthly").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    let body = &res.body;
    assert!(body.contains("Ek IPv4"));
    assert!(body.contains("Sunucuya eklenen genel IPv4 adresleri."));
    assert!(body.contains("Avrupa&#39;ya yakın") || body.contains("Avrupa'ya yakın"));
    assert!(
        body.contains("min=\"1\"") && body.contains("max=\"4\""),
        "bounds"
    );
    let _ = f.ip;

    app.cleanup().await;
}
