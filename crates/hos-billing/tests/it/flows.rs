//! End-to-end billing flows against the real database with mock providers:
//! cart → order → invoice → gateway webhook → paid → provisioning, plus
//! webhook idempotency, partial payments, coupon limits under concurrency and
//! the daily automation driven by a manual clock.

use crate::common::{Env, d, suffix, try_};
use chrono::Days;
use hos_billing::jobs::PollVmTaskPayload;
use hos_billing::payments::{EventOutcome, ManualPayment};
use hos_billing::provisioning::{DomainOutcome, ManualProvisioning, ProvisionOutcome, RunContext};
use hos_core::domain::{DomainStatus, InvoiceStatus, OrderStatus, ProductType, ServiceStatus};
use hos_core::ids::{CouponId, ServiceId};
use hos_core::integrations::gateway::PaymentEventKind;
use hos_core::integrations::panel::AccountRef;
use hos_core::money::{Currency, Money};
use hos_db::enums::{DiscountType, LineItemType};
use hos_db::repo::carts::{self, NewCartItem};
use hos_db::repo::catalog::{self, CouponInput};
use hos_db::repo::{domains, invoices, orders, services};
use serde_json::json;

fn paid(r: &hos_billing::WebhookResult) -> bool {
    matches!(
        r.events.first().map(|e| &e.outcome),
        Some(EventOutcome::PaymentRecorded {
            invoice_paid: true,
            ..
        })
    )
}

async fn service(env: &Env, id: ServiceId) -> services::ServiceRow {
    services::get_service(&env.pool, env.tenant, id)
        .await
        .unwrap()
        .unwrap()
}

async fn coupon(env: &Env, value: &str, max_uses: Option<i32>) -> (CouponId, String) {
    let code = format!("C{}", suffix()).to_uppercase();
    let c = catalog::create_coupon(
        &env.pool,
        env.tenant,
        &CouponInput {
            code: code.clone(),
            description: None,
            discount_type: DiscountType::Percent,
            value: d(value),
            currency: None,
            product_ids: Vec::new(),
            recurring: false,
            new_clients_only: false,
            once_per_client: false,
            max_uses,
            starts_at: None,
            expires_at: None,
        },
    )
    .await
    .unwrap();
    (c.id, code)
}

/// Scenario 1 + 6: hosting order paid by webhook → provisioning job →
/// account on the mock panel → active; re-running never opens a second account.
#[tokio::test]
async fn hosting_order_is_paid_and_provisioned_once() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let gw = env.gateway().await;
    let panel = env.panel().await;
    let product = env
        .product(
            "Starter Hosting",
            ProductType::SharedHosting,
            Some(panel),
            json!({"package": "starter"}),
            "100",
            "0",
        )
        .await;
    let client = env.client("Ayse").await;
    let domain = format!("site-{}.com", suffix());
    let cart = env
        .cart(client, &[Env::hosting_item(product, &domain)])
        .await;

    let out = env.checkout(cart, client, Some(gw)).await;
    assert!(!out.paid);
    assert_eq!(out.quote.total, d("120")); // 100 + KDV %20
    let inv = invoices::get_invoice(&env.pool, t, out.invoice_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inv.status, InvoiceStatus::Unpaid);
    assert_eq!(inv.total, d("120"));
    assert!(
        env.pending_payloads("provision_service").await.is_empty(),
        "on_payment: nothing before payment"
    );

    let res = env.pay(out.invoice_id, gw).await;
    assert!(paid(&res), "{res:?}");
    let inv = invoices::get_invoice(&env.pool, t, out.invoice_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inv.status, InvoiceStatus::Paid);
    let order = orders::get_order(&env.pool, t, out.order_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(order.status, OrderStatus::Accepted);
    let jobs = env.pending_payloads("provision_service").await;
    assert_eq!(jobs.len(), 1);
    let svc_id = out.services[0];
    assert_eq!(jobs[0]["service_id"], json!(svc_id));

    // the job's work
    let o = env
        .billing
        .provision_service(t, svc_id, RunContext::default())
        .await
        .unwrap();
    assert_eq!(o, ProvisionOutcome::Activated);
    let svc = service(&env, svc_id).await;
    assert_eq!(svc.status, ServiceStatus::Active);
    assert!(svc.external_id.is_some());
    let username = svc.username.clone().expect("username");
    let password = env
        .billing
        .service_password(t, svc_id, Some(client))
        .await
        .unwrap()
        .unwrap();
    assert!(password.expose_str().len() >= 8);

    // running the job again is a no-op
    let again = env
        .billing
        .provision_service(t, svc_id, RunContext::default())
        .await
        .unwrap();
    assert_eq!(again, ProvisionOutcome::AlreadyActive);
    let mails = env
        .count("select count(*) from email_log where tenant_id = $1 and template_key in ('order_confirmation', 'invoice_paid', 'service_activated')")
        .await;
    assert_eq!(mails, 3, "one email each, the re-run sends nothing");
    // a crash after the panel call (service still provisioning) adopts the account
    sqlx::query("update services set status = 'provisioning', external_id = null where id = $1")
        .bind(svc_id)
        .execute(&env.pool)
        .await
        .unwrap();
    let adopted = env
        .billing
        .provision_service(t, svc_id, RunContext::default())
        .await
        .unwrap();
    assert_eq!(adopted, ProvisionOutcome::Activated);
    let p = env.billing.registry().panel(t, panel).await.unwrap();
    let accounts = p.list_accounts().await.unwrap();
    assert_eq!(accounts.len(), 1, "exactly one account on the panel");
    let info = p.get_account(&AccountRef::new(username)).await.unwrap();
    assert_eq!(info.account.domain.as_deref(), Some(domain.as_str()));

    let events: Vec<String> = services::service_events(&env.pool, t, svc_id, 50)
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.event)
        .collect();
    assert!(events.contains(&"provisioning_started".to_owned()));
    assert!(events.contains(&"account_created".to_owned()));
    env.cleanup().await;
}

/// Scenario 2 (VPS): IP from the pool, asynchronous creation, task polling → active.
#[tokio::test]
async fn vps_order_gets_pool_ip_and_activates_after_polling() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let gw = env.gateway().await;
    let virt = env.virt(true).await;
    env.ip_pool(virt).await;
    let product = env
        .product(
            "VPS 2",
            ProductType::Vps,
            Some(virt),
            json!({"template": "ubuntu-24.04", "cpu_cores": 2, "memory_mb": 2048, "disk_gb": 40}),
            "250",
            "50",
        )
        .await;
    let client = env.client("Mehmet").await;
    let mut item = NewCartItem::product(product, hos_core::money::BillingCycle::Monthly);
    item.hostname = Some(format!("vps-{}.example.com", suffix()));
    let cart = env.cart(client, &[item]).await;
    let out = env.checkout(cart, client, Some(gw)).await;
    assert_eq!(out.quote.total, d("360")); // (250 + 50 setup) × 1.2
    assert!(paid(&env.pay(out.invoice_id, gw).await));
    let svc_id = out.services[0];

    let o = env
        .billing
        .provision_service(t, svc_id, RunContext::default())
        .await
        .unwrap();
    assert_eq!(o, ProvisionOutcome::InProgress);
    let svc = service(&env, svc_id).await;
    assert_eq!(svc.status, ServiceStatus::Provisioning);
    assert_eq!(svc.dedicated_ip, Some("198.51.100.2".parse().unwrap()));
    let vm = services::vm_for_service(&env.pool, t, svc_id)
        .await
        .unwrap()
        .expect("vm row");
    assert_eq!(vm.primary_ipv4, svc.dedicated_ip);

    let mut done = None;
    for _ in 0..5 {
        let payloads = env.pending_payloads("poll_vm_task").await;
        let p: PollVmTaskPayload =
            serde_json::from_value(payloads.last().expect("poll job").clone()).unwrap();
        if let Some(o) = env
            .billing
            .poll_vm_task(t, &p, RunContext::default())
            .await
            .unwrap()
        {
            done = Some(o);
            break;
        }
    }
    assert_eq!(done, Some(ProvisionOutcome::Activated));
    assert_eq!(service(&env, svc_id).await.status, ServiceStatus::Active);
    let vm = services::vm_for_service(&env.pool, t, svc_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(vm.status, hos_core::integrations::virt::VmStatus::Running);
    let assigned = env
        .count("select count(*) from ip_addresses where tenant_id = $1 and status = 'assigned'")
        .await;
    assert_eq!(assigned, 1);
    // client-area wrapper: power action on an active VM
    env.billing
        .vm_power(
            t,
            svc_id,
            Some(client),
            hos_core::integrations::virt::PowerAction::Reboot,
        )
        .await
        .unwrap();
    env.cleanup().await;
}

/// Scenario 2 (domain): registration through the mock registrar, expiry
/// notice, renewal invoice and renewal at the registrar.
#[tokio::test]
async fn domain_order_registers_and_renews() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let gw = env.gateway().await;
    let registrar = env.registrar().await;
    env.tld_com(Some(registrar)).await;
    let client = env.client("Zeynep").await;
    let name = format!("brand-{}.com", suffix());
    let cart = env
        .cart(
            client,
            &[NewCartItem::domain(LineItemType::DomainRegister, &name, 1)],
        )
        .await;
    let out = env.checkout(cart, client, Some(gw)).await;
    assert_eq!(out.quote.total, d("360"));
    assert!(paid(&env.pay(out.invoice_id, gw).await));
    let domain_id = out.domains[0];
    assert_eq!(env.pending_payloads("register_domain").await.len(), 1);

    let o = env
        .billing
        .register_domain(t, domain_id, RunContext::default())
        .await
        .unwrap();
    assert_eq!(o, DomainOutcome::Completed);
    assert_eq!(
        env.billing
            .register_domain(t, domain_id, RunContext::default())
            .await
            .unwrap(),
        DomainOutcome::AlreadyDone
    );
    let dom = domains::get_domain(&env.pool, t, domain_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(dom.status, DomainStatus::Active);
    let expires = dom.expires_at.expect("expiry");
    assert!(dom.external_id.is_some());
    assert_eq!(dom.next_due_date, Some(expires.date_naive()));

    // 30 days before expiry: notice; 14 days before: renewal invoice
    env.clock.set_date(expires.date_naive() - Days::new(30));
    let r = env.billing.run_daily(t, None).await.unwrap();
    assert_eq!(r.domain_notices_sent, 1);
    assert_eq!(
        env.billing
            .run_daily(t, None)
            .await
            .unwrap()
            .domain_notices_sent,
        0,
        "once"
    );
    env.clock.set_date(expires.date_naive() - Days::new(14));
    let r = env.billing.run_daily(t, None).await.unwrap();
    assert_eq!(r.invoices_created, 1);
    let renewal: hos_core::ids::InvoiceId = sqlx::query_scalar(
        "select i.id from invoices i join invoice_items ii on ii.invoice_id = i.id
         where i.tenant_id = $1 and ii.domain_id = $2 and i.status = 'unpaid'",
    )
    .bind(t)
    .bind(domain_id)
    .fetch_one(&env.pool)
    .await
    .unwrap();
    assert!(paid(&env.pay(renewal, gw).await));
    let jobs = env.pending_payloads("renew_domain").await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(
        env.billing
            .renew_domain(t, domain_id, Some(1), RunContext::default())
            .await
            .unwrap(),
        DomainOutcome::Completed
    );
    let dom = domains::get_domain(&env.pool, t, domain_id)
        .await
        .unwrap()
        .unwrap();
    let new_exp = dom.expires_at.unwrap();
    assert!((new_exp - expires).num_days() >= 365);
    assert_eq!(dom.next_due_date, Some(new_exp.date_naive()));
    // client-area wrapper: nameservers through the registrar
    env.billing
        .domain_set_nameservers(
            t,
            domain_id,
            Some(client),
            &["ns1.example.net".into(), "ns2.example.net".into()],
        )
        .await
        .unwrap();
    env.cleanup().await;
}

/// Scenario 3: a replayed webhook records one payment; an underpayment does
/// not mark the invoice paid; a wrong currency goes to credit.
#[tokio::test]
async fn webhook_replay_partial_payment_and_currency_mismatch() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let gw = env.gateway().await;
    let product = env
        .product(
            "Consulting",
            ProductType::Other,
            None,
            json!({}),
            "100",
            "0",
        )
        .await;
    let client = env.client("Ali").await;
    let cart = env
        .cart(
            client,
            &[NewCartItem::product(
                product,
                hos_core::money::BillingCycle::Monthly,
            )],
        )
        .await;
    let out = env.checkout(cart, client, Some(gw)).await;
    assert_eq!(out.quote.total, d("120"));

    // underpayment
    let r1 = env.start_payment(out.invoice_id, gw).await;
    let res = env
        .webhook(gw, PaymentEventKind::Paid, &r1, try_("50"))
        .await;
    assert!(matches!(
        res.events[0].outcome,
        EventOutcome::PaymentRecorded {
            invoice_paid: false,
            ..
        }
    ));
    let inv = invoices::get_invoice(&env.pool, t, out.invoice_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inv.status, InvoiceStatus::Unpaid);
    assert_eq!(inv.balance, d("70"));
    assert!(env.pending_payloads("provision_service").await.is_empty());
    // replay of the same webhook
    let dup = env
        .webhook(gw, PaymentEventKind::Paid, &r1, try_("50"))
        .await;
    assert_eq!(dup.events[0].outcome, EventOutcome::Duplicate);
    // the rest through a new attempt
    let r2 = env.start_payment(out.invoice_id, gw).await;
    assert!(paid(
        &env.webhook(gw, PaymentEventKind::Paid, &r2, try_("70"))
            .await
    ));
    let again = env
        .webhook(gw, PaymentEventKind::Paid, &r2, try_("70"))
        .await;
    assert_eq!(again.events[0].outcome, EventOutcome::Duplicate);
    let payments = env
        .count("select count(*) from transactions where tenant_id = $1 and kind = 'payment' and status = 'succeeded'")
        .await;
    assert_eq!(payments, 2);
    let inv = invoices::get_invoice(&env.pool, t, out.invoice_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (inv.status, inv.amount_paid),
        (InvoiceStatus::Paid, d("120"))
    );
    assert_eq!(env.pending_payloads("provision_service").await.len(), 1);

    // currency mismatch: credited, invoice untouched
    let cart = env
        .cart(
            client,
            &[NewCartItem::product(
                product,
                hos_core::money::BillingCycle::Monthly,
            )],
        )
        .await;
    let out2 = env.checkout(cart, client, Some(gw)).await;
    let r3 = env.start_payment(out2.invoice_id, gw).await;
    let res = env
        .webhook(
            gw,
            PaymentEventKind::Paid,
            &r3,
            Money::new(d("120"), Currency::USD),
        )
        .await;
    assert_eq!(
        res.events[0].outcome,
        EventOutcome::CurrencyMismatch { credited: d("120") }
    );
    let inv2 = invoices::get_invoice(&env.pool, t, out2.invoice_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inv2.status, InvoiceStatus::Unpaid);
    assert_eq!(
        hos_db::repo::payments::credit_balance(&env.pool, t, client, Currency::USD)
            .await
            .unwrap(),
        d("120")
    );
    // a pending event moves the invoice to payment_pending, a failure back
    let r4 = env.start_payment(out2.invoice_id, gw).await;
    env.webhook(gw, PaymentEventKind::Pending, &r4, try_("120"))
        .await;
    let inv2 = invoices::get_invoice(&env.pool, t, out2.invoice_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inv2.status, InvoiceStatus::PaymentPending);
    env.webhook(gw, PaymentEventKind::Failed, &r4, try_("120"))
        .await;
    let inv2 = invoices::get_invoice(&env.pool, t, out2.invoice_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inv2.status, InvoiceStatus::Unpaid);
    env.cleanup().await;
}

/// A staff-entered payment's reference is its idempotency key (with the
/// integration, or without one): entered again on the same invoice — before
/// or after it paid it — it is recorded once; already on another invoice's
/// payment it is refused, naming that invoice, and nothing is recorded (it
/// used to be dropped silently while the page said "recorded"). Gateway
/// replays stay idempotent (`webhook_replay_partial_payment_and_currency_mismatch`).
#[tokio::test]
async fn manual_payment_reference_is_never_swallowed() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let gw = env.gateway().await;
    let product = env
        .product(
            "Consulting",
            ProductType::Other,
            None,
            json!({}),
            "100",
            "0",
        )
        .await;
    let client = env.client("Havale").await;
    for integration in [Some(gw), None] {
        let mut open = Vec::new();
        for _ in 0..2 {
            let cart = env
                .cart(
                    client,
                    &[NewCartItem::product(
                        product,
                        hos_core::money::BillingCycle::Monthly,
                    )],
                )
                .await;
            open.push(env.checkout(cart, client, Some(gw)).await.invoice_id);
        }
        let (a, b) = (open[0], open[1]);
        let reference = format!("DEKONT-{}", suffix());
        let entry = |invoice, amount: &str, reference: &str| ManualPayment {
            invoice_id: invoice,
            amount: d(amount),
            integration_id: integration,
            method: Some("bank_transfer".into()),
            reference: Some(reference.to_owned()),
            occurred_at: None,
            note: None,
            staff_user_id: None,
        };
        let first = env
            .billing
            .record_manual_payment(t, &entry(a, "50", &reference))
            .await
            .unwrap();
        assert!(!first.duplicate && !first.invoice_paid);

        // Double submit: recorded once.
        let again = env
            .billing
            .record_manual_payment(t, &entry(a, "50", &reference))
            .await
            .unwrap();
        assert!(again.duplicate);
        assert_eq!(again.transaction.id, first.transaction.id);
        assert_eq!(invoice_payments(&env, a).await, 1);
        let inv_a = invoices::get_invoice(&env.pool, t, a)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(inv_a.amount_paid, d("50"));

        // The same reference on another invoice: refused, naming invoice A.
        let err = env
            .billing
            .record_manual_payment(t, &entry(b, "120", &reference))
            .await
            .expect_err("a reference of another invoice is refused");
        let hos_core::CoreError::Conflict(msg) = &err else {
            panic!("expected a conflict, got {err:?}");
        };
        let number = inv_a.number.clone().expect("invoice number");
        assert!(msg.contains(&number) && msg.contains(&reference), "{msg}");
        let inv_b = invoices::get_invoice(&env.pool, t, b)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (inv_b.status, inv_b.amount_paid),
            (InvoiceStatus::Unpaid, d("0"))
        );
        assert_eq!(invoice_payments(&env, b).await, 0, "nothing recorded on B");

        // The rest of A, then the same entry again once A is paid: still a
        // duplicate, never an error or a second payment.
        let rest = format!("{reference}-2");
        let paid = env
            .billing
            .record_manual_payment(t, &entry(a, "70", &rest))
            .await
            .unwrap();
        assert!(paid.invoice_paid);
        let replay = env
            .billing
            .record_manual_payment(t, &entry(a, "70", &rest))
            .await
            .unwrap();
        assert!(replay.duplicate);
        assert_eq!(invoice_payments(&env, a).await, 2);

        // B is paid with its own reference.
        let own = env
            .billing
            .record_manual_payment(t, &entry(b, "120", &format!("{reference}-B")))
            .await
            .unwrap();
        assert!(own.invoice_paid && !own.duplicate);
    }
    env.cleanup().await;
}

/// Succeeded payments recorded on an invoice.
async fn invoice_payments(env: &Env, invoice: hos_core::ids::InvoiceId) -> usize {
    hos_db::repo::payments::invoice_transactions(&env.pool, env.tenant, invoice)
        .await
        .unwrap()
        .iter()
        .filter(|t| t.kind == hos_db::enums::TransactionKind::Payment)
        .count()
}

/// Scenario 7: a coupon with `max_uses = 2` is redeemed exactly twice by
/// four concurrent checkouts.
#[tokio::test]
async fn coupon_limit_holds_under_concurrent_checkouts() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let product = env
        .product("Widget", ProductType::Other, None, json!({}), "100", "0")
        .await;
    let (coupon_id, code) = coupon(&env, "10", Some(2)).await;
    let mut jobs = Vec::new();
    for i in 0..4 {
        let client = env.client(&format!("C{i}")).await;
        let cart = env
            .cart(
                client,
                &[NewCartItem::product(
                    product,
                    hos_core::money::BillingCycle::Monthly,
                )],
            )
            .await;
        carts::set_cart_coupon(&env.pool, t, cart, Some((coupon_id, &code)))
            .await
            .unwrap();
        let billing = env.billing.clone();
        jobs.push(tokio::spawn(async move {
            billing
                .checkout(
                    t,
                    &hos_billing::CheckoutRequest {
                        cart_id: cart,
                        client_id: client,
                        user_id: None,
                        payment_integration_id: None,
                        ip: None,
                        user_agent: None,
                        notes: None,
                    },
                )
                .await
        }));
    }
    let mut ok = 0;
    for j in jobs {
        match j.await.unwrap() {
            Ok(o) => {
                ok += 1;
                assert_eq!(o.quote.discount_total, d("10"));
            }
            Err(e) => assert!(
                matches!(
                    e,
                    hos_core::CoreError::Conflict(_) | hos_core::CoreError::Validation(_)
                ),
                "{e}"
            ),
        }
    }
    assert_eq!(ok, 2);
    let uses: i32 = sqlx::query_scalar("select uses_count from coupons where id = $1")
        .bind(coupon_id)
        .fetch_one(&env.pool)
        .await
        .unwrap();
    assert_eq!(uses, 2);
    assert_eq!(
        env.count("select count(*) from orders where tenant_id = $1")
            .await,
        2
    );
    env.cleanup().await;
}

/// A 100 % coupon gives a zero invoice: paid at checkout, provisioning queued;
/// products without a module land in the manual queue.
#[tokio::test]
async fn zero_total_order_is_paid_and_manual_setup_completes() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let product = env
        .product(
            "Setup Service",
            ProductType::Other,
            None,
            json!({}),
            "100",
            "0",
        )
        .await;
    let (coupon_id, code) = coupon(&env, "100", None).await;
    let client = env.client("Free").await;
    let cart = env
        .cart(
            client,
            &[NewCartItem::product(
                product,
                hos_core::money::BillingCycle::Monthly,
            )],
        )
        .await;
    carts::set_cart_coupon(&env.pool, t, cart, Some((coupon_id, &code)))
        .await
        .unwrap();
    let out = env.checkout(cart, client, None).await;
    assert!(out.paid);
    assert_eq!(out.quote.total, d("0"));
    assert_eq!(env.pending_payloads("provision_service").await.len(), 1);
    let svc = out.services[0];
    assert_eq!(
        env.billing
            .provision_service(t, svc, RunContext::default())
            .await
            .unwrap(),
        ProvisionOutcome::Manual
    );
    assert_eq!(service(&env, svc).await.status, ServiceStatus::Provisioning);
    env.billing
        .complete_manual_provisioning(
            t,
            svc,
            &ManualProvisioning {
                username: Some("manual".into()),
                note: Some("done by hand".into()),
                ..ManualProvisioning::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(service(&env, svc).await.status, ServiceStatus::Active);
    env.cleanup().await;
}

async fn active_hosting(
    env: &Env,
) -> (
    hos_core::ids::IntegrationId,
    hos_core::ids::IntegrationId,
    ServiceId,
) {
    let gw = env.gateway().await;
    let panel = env.panel().await;
    let product = env
        .product(
            "Hosting",
            ProductType::SharedHosting,
            Some(panel),
            json!({"package": "starter"}),
            "100",
            "0",
        )
        .await;
    let client = env.client("Renew").await;
    let cart = env
        .cart(
            client,
            &[Env::hosting_item(
                product,
                &format!("renew-{}.com", suffix()),
            )],
        )
        .await;
    let out = env.checkout(cart, client, Some(gw)).await;
    assert!(paid(&env.pay(out.invoice_id, gw).await));
    let svc = out.services[0];
    assert_eq!(
        env.billing
            .provision_service(env.tenant, svc, RunContext::default())
            .await
            .unwrap(),
        ProvisionOutcome::Activated
    );
    env.complete_jobs("provision_service").await;
    (gw, panel, svc)
}

async fn open_invoice_of(env: &Env, svc: ServiceId) -> invoices::InvoiceRow {
    hos_db::repo::billing_support::open_invoices_for_service(&env.pool, env.tenant, svc)
        .await
        .unwrap()
        .pop()
        .expect("open invoice")
}

/// `billing.automation_groups`: the daily run only touches the services of
/// the selected product groups (invoices, reminders, suspension); lifting
/// the limit lets it catch up with the rest.
#[tokio::test]
async fn automation_limited_to_product_groups() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let (_, _, inside) = active_hosting(&env).await;
    let (_, _, outside) = active_hosting(&env).await;
    let group: uuid::Uuid = sqlx::query_scalar(
        "insert into product_groups (tenant_id, slug, name) values ($1, $2, 'Scoped') returning id",
    )
    .bind(t)
    .bind(format!("g-{}", suffix()))
    .fetch_one(&env.pool)
    .await
    .unwrap();
    sqlx::query("update products set group_id = $1 where id = $2")
        .bind(group)
        .bind(service(&env, inside).await.product_id)
        .execute(&env.pool)
        .await
        .unwrap();
    let scope = json!([group.to_string()]);
    env.setting("billing.automation_groups", scope.clone())
        .await;
    let due = service(&env, inside).await.next_due_date.expect("due date");
    let open = |svc| {
        let pool = env.pool.clone();
        async move {
            hos_db::repo::billing_support::open_invoices_for_service(&pool, t, svc)
                .await
                .unwrap()
                .len()
        }
    };

    env.clock.set_date(due - Days::new(7));
    let r = env.billing.run_daily(t, None).await.unwrap();
    assert_eq!(r.invoices_created, 1, "only the service in the group");
    assert_eq!(open(inside).await, 1);
    assert_eq!(open(outside).await, 0);

    // The other service is invoiced as soon as the limit is lifted, and
    // reminded and suspended only when it is in scope.
    env.setting("billing.automation_groups", json!([])).await;
    let r = env.billing.run_daily(t, None).await.unwrap();
    assert_eq!(r.invoices_created, 1);
    assert_eq!(open(outside).await, 1);

    env.setting("billing.automation_groups", scope).await;
    env.clock.set_date(due - Days::new(3));
    let r = env.billing.run_daily(t, None).await.unwrap();
    assert_eq!(
        r.reminders_sent, 1,
        "one reminder, for the invoice in scope"
    );
    env.clock.set_date(due + Days::new(6));
    let r = env.billing.run_daily(t, None).await.unwrap();
    assert_eq!(r.suspensions_queued, 1);
    let jobs = env.pending_payloads("suspend_service").await;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0]["service_id"], json!(inside));

    // `billing.automation_enforce` off: invoices and notices only.
    env.setting("billing.automation_groups", json!([])).await;
    env.setting("billing.automation_enforce", json!(false))
        .await;
    let r = env.billing.run_daily(t, None).await.unwrap();
    assert_eq!(r.suspensions_queued + r.terminations_queued, 0);
    env.setting("billing.automation_enforce", json!(true)).await;
    let r = env.billing.run_daily(t, None).await.unwrap();
    assert_eq!(
        r.suspensions_queued, 1,
        "the service outside the group follows"
    );
    env.cleanup().await;
}

/// Scenario 4: renewal invoice → reminders → late fee → suspension →
/// termination, with the clock moved day by day.
#[tokio::test]
async fn automation_renews_suspends_and_terminates() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    env.setting(
        "billing.late_fee",
        json!({"type": "fixed", "amount": "25", "after_days": 2}),
    )
    .await;
    let (_gw, panel, svc_id) = active_hosting(&env).await;
    let due = service(&env, svc_id).await.next_due_date.expect("due date");

    env.clock.set_date(due - Days::new(8));
    assert_eq!(
        env.billing
            .run_daily(t, None)
            .await
            .unwrap()
            .invoices_created,
        0
    );
    env.clock.set_date(due - Days::new(7));
    assert_eq!(
        env.billing
            .run_daily(t, None)
            .await
            .unwrap()
            .invoices_created,
        1
    );
    assert_eq!(
        env.billing
            .run_daily(t, None)
            .await
            .unwrap()
            .invoices_created,
        0,
        "idempotent"
    );
    let renewal = open_invoice_of(&env, svc_id).await;
    assert_eq!(renewal.due_date, due);
    assert_eq!(renewal.total, d("120"));
    // The period is its own field on the line: the label does not repeat it.
    let items = invoices::invoice_items(&env.pool, t, renewal.id)
        .await
        .unwrap();
    let domain = service(&env, svc_id).await.domain.expect("domain");
    assert_eq!(items[0].description, format!("Hosting - {domain}"));
    assert!(items[0].period_start.is_some() && items[0].period_end.is_some());

    env.clock.set_date(due - Days::new(3));
    assert_eq!(
        env.billing.run_daily(t, None).await.unwrap().reminders_sent,
        1
    );
    assert_eq!(
        env.billing.run_daily(t, None).await.unwrap().reminders_sent,
        0
    );
    env.clock.set_date(due + Days::new(1));
    assert_eq!(
        env.billing
            .run_daily(t, None)
            .await
            .unwrap()
            .overdue_notices_sent,
        1
    );
    env.clock.set_date(due + Days::new(3));
    let r = env.billing.run_daily(t, None).await.unwrap();
    assert_eq!((r.overdue_notices_sent, r.late_fees_added), (1, 1));
    // The late fee follows the invoice's tax (`billing.late_fee_taxable`,
    // default on): 120 + 25 + 20 % of 25.
    let overdue = open_invoice_of(&env, svc_id).await;
    assert_eq!(overdue.total, d("150"));
    let items = invoices::invoice_items(&env.pool, t, overdue.id)
        .await
        .unwrap();
    let fee = items
        .iter()
        .find(|i| i.item_type == hos_db::enums::InvoiceItemType::LateFee)
        .expect("late fee line");
    assert!(fee.taxable);
    assert!(
        ["Gecikme bedeli", "Late fee"].contains(&fee.description.as_str()),
        "{}",
        fee.description
    );
    assert_eq!(
        env.billing
            .run_daily(t, None)
            .await
            .unwrap()
            .late_fees_added,
        0
    );

    env.clock.set_date(due + Days::new(5));
    assert_eq!(
        env.billing
            .run_daily(t, None)
            .await
            .unwrap()
            .suspensions_queued,
        0
    );
    env.clock.set_date(due + Days::new(6));
    assert_eq!(
        env.billing
            .run_daily(t, None)
            .await
            .unwrap()
            .suspensions_queued,
        1
    );
    let jobs = env.pending_payloads("suspend_service").await;
    assert_eq!(jobs[0]["reason"], json!("overdue"));
    env.billing
        .suspend_service(t, svc_id, Some("overdue"), RunContext::default())
        .await
        .unwrap();
    env.complete_jobs("suspend_service").await;
    let svc = service(&env, svc_id).await;
    assert_eq!(svc.status, ServiceStatus::Suspended);
    let p = env.billing.registry().panel(t, panel).await.unwrap();
    let info = p
        .get_account(&AccountRef::new(svc.username.clone().unwrap()))
        .await
        .unwrap();
    assert!(info.suspended);

    env.clock.set_date(due + Days::new(30));
    assert_eq!(
        env.billing
            .run_daily(t, None)
            .await
            .unwrap()
            .terminations_queued,
        0
    );
    env.clock.set_date(due + Days::new(31));
    assert_eq!(
        env.billing
            .run_daily(t, None)
            .await
            .unwrap()
            .terminations_queued,
        1
    );
    env.billing
        .terminate_service(t, svc_id, RunContext::default())
        .await
        .unwrap();
    assert_eq!(
        service(&env, svc_id).await.status,
        ServiceStatus::Terminated
    );
    assert!(p.list_accounts().await.unwrap().is_empty());
    let cancelled = invoices::get_invoice(&env.pool, t, renewal.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cancelled.status, InvoiceStatus::Cancelled);
    env.cleanup().await;
}

/// Paying an overdue renewal advances the due date (anchor day kept) and
/// queues reactivation of an overdue-suspended service.
#[tokio::test]
async fn paid_renewal_advances_due_date_and_unsuspends() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let (gw, _panel, svc_id) = active_hosting(&env).await;
    let svc = service(&env, svc_id).await;
    let due = svc.next_due_date.unwrap();
    env.clock.set_date(due - Days::new(7));
    env.billing.run_daily(t, None).await.unwrap();
    env.clock.set_date(due + Days::new(6));
    env.billing.run_daily(t, None).await.unwrap();
    env.billing
        .suspend_service(t, svc_id, Some("overdue"), RunContext::default())
        .await
        .unwrap();
    let renewal = open_invoice_of(&env, svc_id).await;
    assert!(paid(&env.pay(renewal.id, gw).await));
    let svc = service(&env, svc_id).await;
    let expected = svc
        .billing_cycle
        .next_due_anchored(due, u32::try_from(svc.anchor_day.unwrap()).unwrap())
        .unwrap();
    assert_eq!(svc.next_due_date, Some(expected));
    assert_eq!(env.pending_payloads("unsuspend_service").await.len(), 1);
    env.billing
        .unsuspend_service(t, svc_id, RunContext::default())
        .await
        .unwrap();
    assert_eq!(service(&env, svc_id).await.status, ServiceStatus::Active);
    env.cleanup().await;
}

/// A paid service of a product set to manual setup is handed to staff: it
/// waits in the manual setup queue (and its counter) until they set it up.
#[tokio::test]
async fn paid_manual_setup_service_waits_in_the_manual_queue() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let gw = env.gateway().await;
    let product = env
        .product("Kurulum", ProductType::Other, None, json!({}), "100", "0")
        .await;
    sqlx::query("update products set auto_setup = 'manual' where tenant_id = $1 and id = $2")
        .bind(t)
        .bind(product)
        .execute(&env.pool)
        .await
        .unwrap();
    let client = env.client("Elle").await;
    let cart = env
        .cart(
            client,
            &[NewCartItem::product(
                product,
                hos_core::money::BillingCycle::Monthly,
            )],
        )
        .await;
    let out = env.checkout(cart, client, Some(gw)).await;
    let svc = out.services[0];
    let before = hos_db::repo::admin::work_counts(&env.pool, t)
        .await
        .unwrap();
    assert!(
        !hos_db::repo::admin::manual_queue(&env.pool, t)
            .await
            .unwrap()
            .iter()
            .any(|s| s.service.id == svc),
        "unpaid: not waiting for staff yet"
    );
    assert!(paid(&env.pay(out.invoice_id, gw).await));
    // Paid: handed to staff (in setup, flagged manual), not left pending.
    let row = service(&env, svc).await;
    assert_eq!(row.status, ServiceStatus::Provisioning);
    assert_eq!(row.module_data["manual"], json!(true));
    let queue = hos_db::repo::admin::manual_queue(&env.pool, t)
        .await
        .unwrap();
    assert!(
        queue.iter().any(|s| s.service.id == svc),
        "paid: in the manual queue"
    );
    let after = hos_db::repo::admin::work_counts(&env.pool, t)
        .await
        .unwrap();
    assert_eq!(after.manual_provisioning, before.manual_provisioning + 1);
    env.cleanup().await;
}

/// Upgrade mid-period: prorated invoice; once paid the plan changes at the panel.
#[tokio::test]
async fn upgrade_is_prorated_and_applied_after_payment() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let (gw, panel, svc_id) = active_hosting(&env).await;
    let bigger = env
        .product(
            "Business Hosting",
            ProductType::SharedHosting,
            Some(panel),
            json!({"package": "business"}),
            "200",
            "0",
        )
        .await;
    let svc = service(&env, svc_id).await;
    let starter = svc.product_id;
    // Not offered yet: the customer is refused, staff may still move it.
    let refused = env
        .billing
        .quote_plan_change(t, svc_id, Some(svc.client_id), bigger)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("not offered"), "{refused}");
    env.billing
        .quote_plan_change(t, svc_id, None, bigger)
        .await
        .expect("staff may change to any product");
    sqlx::query(
        "update products set upgrade_product_ids = array[$2] where tenant_id = $1 and id = $3",
    )
    .bind(t)
    .bind(bigger)
    .bind(svc.product_id)
    .execute(&env.pool)
    .await
    .unwrap();
    let q = env
        .billing
        .quote_plan_change(t, svc_id, Some(svc.client_id), bigger)
        .await
        .unwrap();
    assert!(q.proration.amount > d("0") && q.proration.amount <= d("100"));
    // The preview carries the tax of the upgrade invoice and its total.
    assert_eq!(q.total_due, q.proration.amount + q.tax_amount);
    let order = env
        .billing
        .order_plan_change(t, svc_id, Some(svc.client_id), bigger)
        .await
        .unwrap();
    let invoice = order.invoice_id.expect("upgrade invoice");
    let upgrade_invoice = invoices::get_invoice(&env.pool, t, invoice)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        upgrade_invoice.total, q.total_due,
        "the preview matches the invoice"
    );
    assert_eq!(upgrade_invoice.tax_total, q.tax_amount);
    assert!(paid(&env.pay(invoice, gw).await));
    let jobs = env.pending_payloads("change_package").await;
    assert_eq!(jobs.len(), 1);
    env.billing
        .apply_plan_change(t, order.upgrade_id, RunContext::default())
        .await
        .unwrap();
    let svc = service(&env, svc_id).await;
    assert_eq!(svc.product_id, bigger);
    assert_eq!(svc.recurring_amount, d("200"));
    let p = env.billing.registry().panel(t, panel).await.unwrap();
    let info = p
        .get_account(&AccountRef::new(svc.username.unwrap()))
        .await
        .unwrap();
    assert_eq!(info.package.as_deref(), Some("business"));

    // Revenue by product: the first invoice stays with the plan it was sold
    // under, the upgrade invoice goes to the new plan.
    let from = chrono::Utc::now() - chrono::Duration::days(3650);
    let to = chrono::Utc::now() + chrono::Duration::days(3650);
    let rows = hos_db::repo::reports::revenue_by_product(&env.pool, t, from, to)
        .await
        .unwrap();
    let of = |id| {
        rows.iter()
            .filter(|r| r.product_id == Some(id))
            .map(|r| r.amount)
            .sum::<rust_decimal::Decimal>()
    };
    assert_eq!(of(starter), d("100"), "{rows:?}");
    assert_eq!(of(bigger), q.proration.amount, "{rows:?}");
    assert!(rows.iter().all(|r| r.kind != "other"), "{rows:?}");
    env.cleanup().await;
}

/// Two monthly plans (3000 and 5990 TRY) sharing an "IP bloğu" option group
/// (/29 at 410 TRY), and a "Yedekleme" option (daily at 150 TRY) only the
/// first plan offers; the first plan may change to the second.
struct OptionPlans {
    node1: hos_core::ids::ProductId,
    node2: hos_core::ids::ProductId,
    /// Both options selected (`config_selections`).
    selections: serde_json::Value,
    ip_option: String,
}

async fn option_plans(env: &Env) -> OptionPlans {
    let t = env.tenant;
    let monthly = hos_core::money::BillingCycle::Monthly;
    let node1 = env
        .product(
            "Cloud Node 1",
            ProductType::Other,
            None,
            json!({}),
            "3000",
            "0",
        )
        .await;
    let node2 = env
        .product(
            "Cloud Node 2",
            ProductType::Other,
            None,
            json!({}),
            "5990",
            "0",
        )
        .await;
    let option = |group_name: String, name: &'static str, key: &'static str| {
        let pool = env.pool.clone();
        async move {
            let group = catalog::create_config_option_group(&pool, t, &group_name, None)
                .await
                .unwrap();
            let option = catalog::create_config_option(
                &pool,
                t,
                group,
                name,
                hos_db::enums::ConfigOptionType::Dropdown,
                Some(key),
                &json!({}),
                0,
            )
            .await
            .unwrap();
            (group, option)
        }
    };
    let (shared, ip) = option(format!("IP {}", suffix()), "IP bloğu", "ip_block").await;
    let (only_first, backup) = option(format!("Yedek {}", suffix()), "Yedekleme", "backup").await;
    let ip29 = catalog::create_config_option_value(&env.pool, t, ip, "/29", "29", &json!({}), 0)
        .await
        .unwrap();
    let daily =
        catalog::create_config_option_value(&env.pool, t, backup, "Günlük", "daily", &json!({}), 0)
            .await
            .unwrap();
    for (value, price) in [(ip29, "410"), (daily, "150")] {
        catalog::set_config_option_price(
            &env.pool,
            t,
            value,
            Currency::TRY,
            monthly,
            d(price),
            d("0"),
        )
        .await
        .unwrap();
    }
    for (group, product) in [(shared, node1), (shared, node2), (only_first, node1)] {
        catalog::attach_config_group(&env.pool, t, group, product)
            .await
            .unwrap();
    }
    sqlx::query(
        "update products set upgrade_product_ids = array[$2] where tenant_id = $1 and id = $3",
    )
    .bind(t)
    .bind(node2)
    .bind(node1)
    .execute(&env.pool)
    .await
    .unwrap();
    OptionPlans {
        node1,
        node2,
        selections: json!({
            ip.to_string(): {"value_id": ip29.to_string()},
            backup.to_string(): {"value_id": daily.to_string()},
        }),
        ip_option: ip.to_string(),
    }
}

/// A client in USD (derived from TRY at `rate`, no margin) with a paid,
/// active service of `plans.node1` with both options.
async fn usd_service_with_options(
    env: &Env,
    plans: &OptionPlans,
    gw: hos_core::ids::IntegrationId,
    rate: &str,
) -> (hos_billing::CheckoutOutcome, ServiceId) {
    let t = env.tenant;
    env.billing
        .set_currency_rate(
            t,
            Currency::USD,
            &hos_db::repo::fx::RateSettings {
                source: hos_db::enums::RateSource::Manual,
                margin_percent: d("0"),
                manual_rate: Some(d(rate)),
            },
        )
        .await
        .unwrap();
    let client = env.client("Dolar").await;
    sqlx::query("update clients set currency = 'USD' where tenant_id = $1 and id = $2")
        .bind(t)
        .bind(client)
        .execute(&env.pool)
        .await
        .unwrap();
    let cart = carts::create_cart(&env.pool, t, Currency::USD, None, Some(client), None)
        .await
        .unwrap();
    let mut item = NewCartItem::product(plans.node1, hos_core::money::BillingCycle::Monthly);
    item.config_selections = plans.selections.clone();
    carts::add_item(&env.pool, t, cart.id, &item).await.unwrap();
    let out = env.checkout(cart.id, client, Some(gw)).await;
    assert!(paid(&env.pay(out.invoice_id, gw).await));
    let svc = out.services[0];
    // Set up by hand (the product has no module): active, renewing.
    sqlx::query("update services set status = 'active' where tenant_id = $1 and id = $2")
        .bind(t)
        .bind(svc)
        .execute(&env.pool)
        .await
        .unwrap();
    (out, svc)
}

/// In a derived currency a product with options is charged part by part
/// (3000 + 410 + 150 TRY → 59.18 + 8.09 + 2.96 = 70.23 USD); its renewal
/// price — shown at checkout, stored on the service, on the renewal invoice
/// and after a rate change — converts the same parts, so at the same rate
/// the renewal equals the first charge (it was 70.22: 3560 TRY at once).
#[tokio::test]
async fn first_charge_and_renewal_convert_options_alike() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let gw = env.gateway().await;
    let plans = option_plans(&env).await;
    let (out, svc_id) = usd_service_with_options(&env, &plans, gw, "0.0197256167").await;
    let fx = hos_db::repo::fx::rate(&env.pool, t, Currency::USD)
        .await
        .unwrap();
    let by_parts = |fx: &hos_core::fx::FxRate| {
        fx.convert(d("3000")) + fx.convert(d("410")) + fx.convert(d("150"))
    };
    let first = by_parts(&fx);
    assert_eq!(first, d("70.23"));
    assert_ne!(
        first,
        fx.convert(d("3560")),
        "the test needs a rounding gap"
    );

    // Checkout: the line, its renewal and the renewal summary agree.
    let line = &out.quote.lines[0];
    assert_eq!(line.amount, first);
    assert_eq!(line.recurring_amount, first);
    assert_eq!(out.quote.recurring[0].amount, first);
    let items = invoices::invoice_items(&env.pool, t, out.invoice_id)
        .await
        .unwrap();
    assert_eq!(items[0].amount, first, "first charge");
    let svc = service(&env, svc_id).await;
    assert_eq!(svc.recurring_amount, first);
    assert_eq!(svc.base_recurring_amount, Some(d("3560")));

    // The renewal invoice converts the same parts.
    env.clock
        .set_date(svc.next_invoice_date.expect("next invoice date"));
    env.billing.run_daily(t, None).await.unwrap();
    let renewal = open_invoice_of(&env, svc_id).await;
    let items = invoices::invoice_items(&env.pool, t, renewal.id)
        .await
        .unwrap();
    assert_eq!(items[0].amount, first, "renewal == first charge");
    let mut parts = items[0].base_unit_parts.clone().expect("parts");
    parts.sort();
    assert_eq!(parts, vec![d("150"), d("410"), d("3000")]);

    // A new rate re-prices the service and the open renewal part by part.
    env.billing
        .set_currency_rate(
            t,
            Currency::USD,
            &hos_db::repo::fx::RateSettings {
                source: hos_db::enums::RateSource::Manual,
                margin_percent: d("0"),
                manual_rate: Some(d("0.0205")),
            },
        )
        .await
        .unwrap();
    let fx2 = hos_db::repo::fx::rate(&env.pool, t, Currency::USD)
        .await
        .unwrap();
    let second = by_parts(&fx2);
    assert_ne!(
        second,
        fx2.convert(d("3560")),
        "the test needs a rounding gap"
    );
    assert_eq!(service(&env, svc_id).await.recurring_amount, second);
    let items = invoices::invoice_items(&env.pool, t, renewal.id)
        .await
        .unwrap();
    assert_eq!(items[0].amount, second);
    env.cleanup().await;
}

/// A plan change keeps the options the new plan offers (same option and
/// value, at its option price) and drops the others, saying so: the preview,
/// the upgrade invoice and the new renewal price include the kept option
/// (5990 + 410 TRY, prorated against 3000 + 410 + 150), converted part by
/// part in the client's currency. It used to quote the plan alone.
#[tokio::test]
async fn plan_change_keeps_offered_options_and_drops_the_rest() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let gw = env.gateway().await;
    let plans = option_plans(&env).await;
    let (_, svc_id) = usd_service_with_options(&env, &plans, gw, "0.0197256167").await;
    let fx = hos_db::repo::fx::rate(&env.pool, t, Currency::USD)
        .await
        .unwrap();
    let svc = service(&env, svc_id).await;
    assert_eq!(svc.module_data["options"]["backup"], json!("daily"));

    let q = env
        .billing
        .quote_plan_change(t, svc_id, Some(svc.client_id), plans.node2)
        .await
        .unwrap();
    let new_price = fx.convert(d("5990")) + fx.convert(d("410"));
    assert_eq!(new_price, d("126.25"));
    assert_eq!(q.base_new_recurring_amount, Some(d("6400")));
    assert_eq!(
        q.new_recurring_amount, new_price,
        "per part, with the IP block"
    );
    assert_eq!(q.dropped_options, vec!["Yedekleme: Günlük".to_owned()]);
    assert_eq!(
        q.config_selections
            .as_object()
            .map(|m| m.keys().cloned().collect::<Vec<_>>()),
        Some(vec![plans.ip_option.clone()])
    );
    let end = svc.next_due_date.expect("due date");
    let start = end
        .checked_sub_months(chrono::Months::new(1))
        .expect("start");
    let expected = hos_billing::pricing::prorate(
        d("3560"),
        d("6400"),
        start,
        end,
        hos_billing::Clock::today(&*env.clock),
        Currency::TRY,
    )
    .unwrap();
    assert_eq!(q.base_amount, Some(expected.amount));
    assert_eq!(q.proration.amount, fx.convert(expected.amount));

    // Ordered: the upgrade invoice is the preview; paid, the change applies.
    let order = env
        .billing
        .order_plan_change(t, svc_id, Some(svc.client_id), plans.node2)
        .await
        .unwrap();
    let invoice = order.invoice_id.expect("upgrade invoice");
    let inv = invoices::get_invoice(&env.pool, t, invoice)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inv.total, q.total_due);
    assert!(paid(&env.pay(invoice, gw).await));
    env.billing
        .apply_plan_change(t, order.upgrade_id, RunContext::default())
        .await
        .unwrap();
    let svc = service(&env, svc_id).await;
    assert_eq!(svc.product_id, plans.node2);
    assert_eq!(svc.base_recurring_amount, Some(d("6400")));
    assert_eq!(svc.recurring_amount, new_price);
    assert_eq!(svc.config_selections, q.config_selections, "backup dropped");
    assert_eq!(svc.module_data["options"], json!({"ip_block": "29"}));

    // The next renewal bills the new plan with the kept option.
    env.clock
        .set_date(svc.next_invoice_date.expect("next invoice date"));
    env.billing.run_daily(t, None).await.unwrap();
    let renewal = open_invoice_of(&env, svc_id).await;
    let items = invoices::invoice_items(&env.pool, t, renewal.id)
        .await
        .unwrap();
    assert_eq!(items[0].amount, new_price);
    env.cleanup().await;
}
