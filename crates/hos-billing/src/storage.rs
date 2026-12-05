//! Object-storage services: one account on an S3-compatible store
//! ([`ObjectStorage`](hos_core::integrations::ObjectStorage)) per service.
//!
//! | Service field | Holds |
//! |---|---|
//! | `external_id` | account id on the store ([`storage_uid`]) |
//! | `username` | S3 access key |
//! | `password_enc` | S3 secret key, sealed like a service password |
//! | `module_data.storage` | [`StorageDetails`]: endpoint, region, limits |
//! | `module_data.usage` | last [`StorageUsage`](hos_core::integrations::storage::StorageUsage) |
//!
//! Product module settings: `quota_gb` (GiB, empty = unlimited) and
//! `max_buckets`.

use hos_core::CoreError;
use hos_core::domain::IntegrationCategory;
use hos_core::error::IntegrationError;
use hos_core::ids::{ClientId, IntegrationId, ServiceId, TenantId, UserId};
use hos_core::integrations::storage::{StorageAccountSpec, StorageKeys, StorageLimits};
use hos_db::enums::ActorKind;
use hos_db::repo::catalog::ProductRow;
use hos_db::repo::clients;
use hos_db::repo::services::{self, NewServiceEvent, ProvisioningUpdate, ServiceRow};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::provisioning::{ProvisionOutcome, RunContext, module_settings};
use crate::secrets;
use crate::{Billing, BillingResult};

const GIB: u64 = 1 << 30;
/// Largest quota a product can set (1 EiB would overflow nothing, but no
/// store is that big).
const MAX_QUOTA_GB: u64 = 10_000_000;

/// What the client area shows about a storage service
/// (`module_data.storage`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageDetails {
    /// S3 endpoint URL.
    pub endpoint: String,
    /// Region name.
    pub region: String,
    /// Quota in GiB (`None` = unlimited).
    pub quota_gb: Option<u64>,
    /// Bucket limit.
    pub max_buckets: Option<u32>,
}

impl StorageDetails {
    /// Reads `module_data.storage` of a service.
    pub fn of(svc: &ServiceRow) -> Option<Self> {
        serde_json::from_value(svc.module_data.get("storage")?.clone()).ok()
    }
}

fn number(m: &Map<String, Value>, key: &str) -> Option<u64> {
    match m.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Limits a product's module settings ask for.
pub fn storage_limits(settings: &Map<String, Value>) -> StorageLimits {
    StorageLimits {
        quota_bytes: number(settings, "quota_gb")
            .filter(|gb| *gb > 0)
            .map(|gb| gb.min(MAX_QUOTA_GB) * GIB),
        max_buckets: number(settings, "max_buckets")
            .filter(|n| *n > 0)
            .and_then(|n| u32::try_from(n).ok()),
    }
}

/// Account id of a service on the store. Derived from the service id, so a
/// retried provisioning run finds the account an earlier run created.
pub fn storage_uid(service_id: ServiceId) -> String {
    let hex = service_id.as_uuid().simple().to_string();
    format!("hos-{}", &hex[hex.len() - 16..])
}

fn details(
    limits: &StorageLimits,
    endpoint: hos_core::integrations::storage::StorageEndpoint,
) -> Value {
    json!({
        "storage": StorageDetails {
            endpoint: endpoint.url,
            region: endpoint.region,
            quota_gb: limits.quota_bytes.map(|b| b / GIB),
            max_buckets: limits.max_buckets,
        }
    })
}

impl Billing {
    /// Opens the storage account of a paid service.
    pub(crate) async fn provision_storage(
        &self,
        tenant_id: TenantId,
        svc: &ServiceRow,
        product: &ProductRow,
        integration_id: IntegrationId,
        ctx: RunContext,
    ) -> BillingResult<ProvisionOutcome> {
        let limits = storage_limits(&module_settings(product, svc));
        let uid = storage_uid(svc.id);
        let Some((mut tx, _)) = self
            .begin_provisioning(
                tenant_id,
                svc.id,
                ctx,
                &format!("creating storage account {uid}"),
            )
            .await?
        else {
            return Ok(ProvisionOutcome::AlreadyActive);
        };
        services::update_provisioning(
            &mut *tx,
            tenant_id,
            svc.id,
            &ProvisioningUpdate {
                integration_id: Some(integration_id),
                ..Default::default()
            },
        )
        .await?;
        tx.commit().await?;

        let client = clients::get_client(self.pool(), tenant_id, svc.client_id)
            .await?
            .ok_or_else(|| CoreError::not_found("client", svc.client_id))?;
        let store = self.registry().storage(tenant_id, integration_id).await?;
        let spec = StorageAccountSpec {
            uid: uid.clone(),
            display_name: client.display_name(),
            limits,
        };
        let (keys, adopted) = match store.create_account(&spec).await {
            Ok(acc) => (acc.keys, false),
            // An earlier run of this job created the account and stopped
            // before its keys were stored: take it over with fresh keys.
            Err(IntegrationError::Conflict(_)) => {
                store.set_limits(&uid, &limits).await?;
                (store.rotate_keys(&uid).await?, true)
            }
            Err(e) => return Err(e.into()),
        };
        let update = ProvisioningUpdate {
            integration_id: Some(integration_id),
            external_id: Some(uid.clone()),
            username: Some(keys.access_key.clone()),
            password_enc: Some(self.seal_storage_secret(tenant_id, svc.id, &keys)?),
            module_data: Some(details(&limits, store.endpoint())),
            ..Default::default()
        };
        let msg = if adopted {
            format!("adopted existing storage account {uid}")
        } else {
            format!("storage account {uid} created")
        };
        self.finish_activation(
            tenant_id,
            svc.id,
            &update,
            NewServiceEvent {
                job_id: ctx.job_id,
                actor_kind: Some(ActorKind::System),
                ..NewServiceEvent::info("account_created", &msg)
            },
        )
        .await
    }

    fn seal_storage_secret(
        &self,
        tenant_id: TenantId,
        service_id: ServiceId,
        keys: &StorageKeys,
    ) -> BillingResult<Vec<u8>> {
        secrets::seal(
            self.secret_box(),
            keys.secret_key.expose_str(),
            &secrets::service_password_aad(tenant_id, service_id),
        )
    }

    /// Applies the limits of `settings` to a storage service and records
    /// them on it (plan change).
    pub(crate) async fn apply_storage_limits(
        &self,
        tenant_id: TenantId,
        svc: &ServiceRow,
        integration_id: IntegrationId,
        settings: &Map<String, Value>,
    ) -> BillingResult<()> {
        let Some(uid) = svc.external_id.as_deref() else {
            return Ok(());
        };
        let limits = storage_limits(settings);
        let store = self.registry().storage(tenant_id, integration_id).await?;
        store.set_limits(uid, &limits).await?;
        services::update_provisioning(
            self.pool(),
            tenant_id,
            svc.id,
            &ProvisioningUpdate {
                module_data: Some(details(&limits, store.endpoint())),
                ..Default::default()
            },
        )
        .await?;
        Ok(())
    }

    /// Replaces the S3 keys of a storage service; the old keys stop working
    /// at once. `client_id` restricts the call to that client's services.
    pub async fn rotate_storage_keys(
        &self,
        tenant_id: TenantId,
        service_id: ServiceId,
        client_id: Option<ClientId>,
        actor: Option<UserId>,
    ) -> BillingResult<()> {
        let svc = self
            .authorize_service(tenant_id, service_id, client_id)
            .await?;
        let no_account = || CoreError::validation("this service has no storage account");
        let integration_id = svc.integration_id.ok_or_else(no_account)?;
        let uid = svc.external_id.clone().ok_or_else(no_account)?;
        if self
            .registry()
            .get(tenant_id, integration_id)
            .await?
            .category
            != IntegrationCategory::Storage
        {
            return Err(no_account());
        }
        if svc.status != hos_core::domain::ServiceStatus::Active {
            return Err(CoreError::validation(
                "keys can only be renewed while the service is active",
            ));
        }
        let store = self.registry().storage(tenant_id, integration_id).await?;
        let keys = store.rotate_keys(&uid).await?;
        services::update_provisioning(
            self.pool(),
            tenant_id,
            service_id,
            &ProvisioningUpdate {
                username: Some(keys.access_key.clone()),
                password_enc: Some(self.seal_storage_secret(tenant_id, service_id, &keys)?),
                ..Default::default()
            },
        )
        .await?;
        services::log_event(
            self.pool(),
            tenant_id,
            service_id,
            &NewServiceEvent {
                actor_kind: actor.map(|_| ActorKind::User),
                actor_id: actor.map(Into::into),
                ..NewServiceEvent::info("keys_rotated", "storage access keys renewed")
            },
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_from_settings() {
        let m = |v: Value| v.as_object().cloned().unwrap();
        assert_eq!(
            storage_limits(&m(json!({"quota_gb": 250, "max_buckets": "20"}))),
            StorageLimits {
                quota_bytes: Some(250 * GIB),
                max_buckets: Some(20),
            }
        );
        assert_eq!(
            storage_limits(&m(json!({"quota_gb": "", "max_buckets": 0}))),
            StorageLimits::default()
        );
    }

    #[test]
    fn uid_is_stable_and_valid() {
        let id = ServiceId::new();
        let uid = storage_uid(id);
        assert_eq!(uid, storage_uid(id));
        assert_eq!(uid.len(), 20);
        assert!(hos_storage::valid_uid(&uid));
    }
}
