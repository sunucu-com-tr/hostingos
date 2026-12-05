//! Runs the whole account lifecycle against a real Ceph Object Gateway.
//! Ignored by default; set `HOS_TEST_RGW_ENDPOINT`, `HOS_TEST_RGW_ACCESS_KEY`
//! and `HOS_TEST_RGW_SECRET_KEY` and run with `--ignored`.

use hos_core::IntegrationError;
use hos_core::integrations::storage::{StorageAccountSpec, StorageLimits};
use hos_core::net::OutboundPolicy;
use serde_json::json;

#[tokio::test]
#[ignore = "needs a Ceph Object Gateway"]
async fn lifecycle_on_a_real_gateway() {
    let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} is not set"));
    let store = hos_storage::build_with_policy(
        "ceph_rgw",
        &json!({
            "endpoint": var("HOS_TEST_RGW_ENDPOINT"),
            "access_key": var("HOS_TEST_RGW_ACCESS_KEY"),
        }),
        &json!({"secret_key": var("HOS_TEST_RGW_SECRET_KEY")}),
        OutboundPolicy::Unrestricted,
    )
    .unwrap();
    store.test_connection().await.unwrap();

    let uid = format!("hos-live-{}", std::process::id());
    let spec = StorageAccountSpec {
        uid: uid.clone(),
        display_name: "Live test & co".into(),
        limits: StorageLimits {
            quota_bytes: Some(5 << 30),
            max_buckets: Some(7),
        },
    };
    let created = store.create_account(&spec).await.unwrap();
    assert!(!created.keys.access_key.is_empty());
    assert!(matches!(
        store.create_account(&spec).await,
        Err(IntegrationError::Conflict(_))
    ));

    let usage = store.usage(&uid).await.unwrap();
    assert_eq!(usage.bytes_used, 0);
    assert_eq!(usage.limits.quota_bytes, Some(5 << 30));
    assert_eq!(usage.limits.max_buckets, Some(7));
    assert_eq!(usage.buckets, Some(0));

    store
        .set_limits(
            &uid,
            &StorageLimits {
                quota_bytes: Some(9 << 30),
                max_buckets: Some(3),
            },
        )
        .await
        .unwrap();
    let usage = store.usage(&uid).await.unwrap();
    assert_eq!(usage.limits.quota_bytes, Some(9 << 30));
    assert_eq!(usage.limits.max_buckets, Some(3));

    store.suspend(&uid).await.unwrap();
    store.unsuspend(&uid).await.unwrap();

    let rotated = store.rotate_keys(&uid).await.unwrap();
    assert_ne!(rotated.access_key, created.keys.access_key);

    store.terminate(&uid).await.unwrap();
    assert!(matches!(
        store.terminate(&uid).await,
        Err(IntegrationError::NotFound(_))
    ));
    assert!(matches!(
        store.usage(&uid).await,
        Err(IntegrationError::NotFound(_))
    ));
}
