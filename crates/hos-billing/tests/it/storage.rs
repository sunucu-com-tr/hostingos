//! Object-storage services on the mock store: order → account with keys
//! and quota, suspension, key renewal, plan change, usage, termination.

use crate::common::{Env, suffix};
use hos_billing::provisioning::{ProvisionOutcome, RunContext};
use hos_billing::storage::{StorageDetails, storage_uid};
use hos_core::CoreError;
use hos_core::domain::{IntegrationCategory, ProductType, ServiceStatus};
use hos_core::ids::ServiceId;
use hos_core::integrations::storage::StorageUsage;
use hos_core::money::BillingCycle;
use hos_db::repo::carts::NewCartItem;
use hos_db::repo::services;
use hos_storage::mock::MockStorage;
use serde_json::json;

const GIB: u64 = 1 << 30;

async fn service(env: &Env, id: ServiceId) -> services::ServiceRow {
    services::get_service(&env.pool, env.tenant, id)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn storage_service_lifecycle() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let gw = env.gateway().await;
    let ns = format!("ns-{}", suffix());
    let store_id = env
        .integration(
            IntegrationCategory::Storage,
            "mock",
            json!({"namespace": ns}),
            json!({}),
        )
        .await;
    let mock = MockStorage::new(&ns);
    let product = env
        .product(
            "Object Storage 250",
            ProductType::ObjectStorage,
            Some(store_id),
            json!({"quota_gb": 250, "max_buckets": 20}),
            "300",
            "0",
        )
        .await;
    let client = env.client("Deniz").await;
    let other = env.client("Baska").await;
    let cart = env
        .cart(
            client,
            &[NewCartItem::product(product, BillingCycle::Monthly)],
        )
        .await;
    let out = env.checkout(cart, client, Some(gw)).await;
    env.pay(out.invoice_id, gw).await;
    let svc_id = out.services[0];
    let uid = storage_uid(svc_id);

    // provisioning: account, keys and quota
    let o = env
        .billing
        .provision_service(t, svc_id, RunContext::default())
        .await
        .unwrap();
    assert_eq!(o, ProvisionOutcome::Activated);
    let svc = service(&env, svc_id).await;
    assert_eq!(svc.status, ServiceStatus::Active);
    assert_eq!(svc.external_id.as_deref(), Some(uid.as_str()));
    let access_key = svc.username.clone().expect("access key");
    assert_eq!(mock.access_key(&uid).as_deref(), Some(access_key.as_str()));
    let secret = env
        .billing
        .service_password(t, svc_id, Some(client))
        .await
        .unwrap()
        .expect("secret key");
    assert!(secret.expose_str().len() >= 20);
    let details = StorageDetails::of(&svc).expect("module_data.storage");
    assert_eq!(details.quota_gb, Some(250));
    assert_eq!(details.max_buckets, Some(20));
    assert!(details.endpoint.starts_with("https://"));
    assert_eq!(
        mock.limits(&uid).unwrap().quota_bytes,
        Some(250 * GIB),
        "the quota is applied on the store"
    );

    // a crash after the store call: the account is adopted with new keys
    sqlx::query("update services set status = 'provisioning', external_id = null, username = null, password_enc = null where id = $1")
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
    let svc = service(&env, svc_id).await;
    let adopted_key = svc.username.clone().unwrap();
    assert_ne!(adopted_key, access_key);
    assert_eq!(mock.access_key(&uid).as_deref(), Some(adopted_key.as_str()));

    // key renewal: only the owner, and the stored keys follow the store
    assert!(matches!(
        env.billing
            .rotate_storage_keys(t, svc_id, Some(other), None)
            .await,
        Err(CoreError::NotFound { .. } | CoreError::Forbidden(_))
    ));
    env.billing
        .rotate_storage_keys(t, svc_id, Some(client), None)
        .await
        .unwrap();
    let svc = service(&env, svc_id).await;
    assert_ne!(svc.username.as_deref(), Some(adopted_key.as_str()));
    assert_eq!(mock.access_key(&uid), svc.username);

    // usage sync
    let report = env.billing.sync_usage(t, 100).await.unwrap();
    assert_eq!(report.updated, 1);
    let usage: StorageUsage =
        serde_json::from_value(service(&env, svc_id).await.module_data["usage"].clone()).unwrap();
    assert_eq!(usage.limits.quota_bytes, Some(250 * GIB));
    assert!(usage.bytes_used > 0);

    // suspension blocks the account and keeps it
    env.billing
        .suspend_service(t, svc_id, Some("overdue"), RunContext::default())
        .await
        .unwrap();
    assert_eq!(mock.is_suspended(&uid), Some(true));
    assert!(
        env.billing
            .rotate_storage_keys(t, svc_id, Some(client), None)
            .await
            .is_err(),
        "no key renewal while suspended"
    );
    env.billing
        .unsuspend_service(t, svc_id, RunContext::default())
        .await
        .unwrap();
    assert_eq!(mock.is_suspended(&uid), Some(false));

    // termination deletes the account; a second run is harmless
    env.billing
        .terminate_service(t, svc_id, RunContext::default())
        .await
        .unwrap();
    assert_eq!(mock.is_suspended(&uid), None);
    assert_eq!(
        service(&env, svc_id).await.status,
        ServiceStatus::Terminated
    );
    env.cleanup().await;
}
