//! In-memory object store for demos and tests. Nothing is stored anywhere;
//! integrations with the same namespace share their accounts.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use async_trait::async_trait;
use chrono::Utc;
use hos_core::IntegrationError;
use hos_core::crypto::generate_token;
use hos_core::domain::IntegrationCategory;
use hos_core::integrations::storage::{
    StorageAccount, StorageAccountSpec, StorageEndpoint, StorageKeys, StorageLimits, StorageUsage,
};
use hos_core::integrations::{
    ConnectionInfo, FieldReader, FieldSpec, IntegrationDescriptor, ObjectStorage,
};
use hos_core::secret::SecretString;
use serde_json::Value;

/// `integrations.kind` of the mock store.
pub const KIND: &str = "mock";

const ENDPOINT: &str = "https://s3.mock.invalid";

/// Admin form schema.
pub fn descriptor() -> IntegrationDescriptor {
    IntegrationDescriptor::new(
        KIND,
        "Demo object storage (simulated)",
        IntegrationCategory::Storage,
    )
    .description(
        "In-memory object store for demos and tests. Nothing is provisioned on a real server.",
    )
    .config_field(
        FieldSpec::text("namespace", "Namespace")
            .default_value("default")
            .help("Integrations with the same namespace share accounts"),
    )
    .config_field(
        FieldSpec::text("fail_operations", "Failing operations")
            .placeholder("suspend, usage")
            .help("Comma-separated method names that return a provider error"),
    )
}

#[derive(Debug, Clone)]
struct MockAccount {
    keys: StorageKeys,
    limits: StorageLimits,
    suspended: bool,
}

type Store = Arc<Mutex<BTreeMap<String, MockAccount>>>;

fn registry() -> &'static Mutex<HashMap<String, Store>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Store>>> = OnceLock::new();
    REGISTRY.get_or_init(Mutex::default)
}

/// The simulated store.
#[derive(Debug, Clone)]
pub struct MockStorage {
    store: Store,
    fail: HashSet<String>,
}

fn new_keys() -> StorageKeys {
    let token = generate_token();
    let id: String = token
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(20)
        .collect::<String>()
        .to_ascii_uppercase();
    StorageKeys {
        access_key: id,
        secret_key: SecretString::from(generate_token()),
    }
}

impl MockStorage {
    /// A store in `namespace`.
    pub fn new(namespace: &str) -> Self {
        let mut reg = registry().lock().unwrap_or_else(PoisonError::into_inner);
        Self {
            store: Arc::clone(reg.entry(namespace.to_owned()).or_default()),
            fail: HashSet::new(),
        }
    }

    /// Builds from `integrations.config` (no secrets are used).
    pub fn from_config(config: &Value) -> Result<Self, IntegrationError> {
        let cfg = FieldReader::config(config);
        let mut out = Self::new(&cfg.string_or("namespace", "default")?);
        out.fail = cfg
            .opt_str("fail_operations")?
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        Ok(out)
    }

    /// Makes `operation` (a trait method name) fail with a provider error.
    #[must_use]
    pub fn failing(mut self, operation: &str) -> Self {
        self.fail.insert(operation.to_owned());
        self
    }

    /// Whether the account exists and is suspended (for tests).
    pub fn is_suspended(&self, uid: &str) -> Option<bool> {
        self.lock().get(uid).map(|a| a.suspended)
    }

    /// Limits of an account (for tests).
    pub fn limits(&self, uid: &str) -> Option<StorageLimits> {
        self.lock().get(uid).map(|a| a.limits)
    }

    /// Access key of an account (for tests).
    pub fn access_key(&self, uid: &str) -> Option<String> {
        self.lock().get(uid).map(|a| a.keys.access_key.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, MockAccount>> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn check(&self, operation: &'static str) -> Result<(), IntegrationError> {
        if self.fail.contains(operation) {
            Err(IntegrationError::remote(
                Some(500),
                format!("simulated failure of {operation}"),
            ))
        } else {
            Ok(())
        }
    }

    fn with<T>(
        &self,
        uid: &str,
        f: impl FnOnce(&mut MockAccount) -> T,
    ) -> Result<T, IntegrationError> {
        self.lock()
            .get_mut(uid)
            .map(f)
            .ok_or_else(|| IntegrationError::NotFound(format!("no storage account `{uid}`")))
    }
}

#[async_trait]
impl ObjectStorage for MockStorage {
    fn kind(&self) -> &'static str {
        KIND
    }

    async fn test_connection(&self) -> Result<ConnectionInfo, IntegrationError> {
        self.check("test_connection")?;
        Ok(ConnectionInfo {
            server_version: Some("mock".into()),
            details: Some(format!("{} accounts", self.lock().len())),
        })
    }

    fn endpoint(&self) -> StorageEndpoint {
        StorageEndpoint {
            url: ENDPOINT.into(),
            region: "us-east-1".into(),
        }
    }

    async fn create_account(
        &self,
        spec: &StorageAccountSpec,
    ) -> Result<StorageAccount, IntegrationError> {
        self.check("create_account")?;
        if !crate::valid_uid(&spec.uid) {
            return Err(IntegrationError::InvalidInput(format!(
                "`{}` is not a valid storage account name",
                spec.uid
            )));
        }
        let mut store = self.lock();
        if store.contains_key(&spec.uid) {
            return Err(IntegrationError::Conflict(format!(
                "storage account `{}` exists",
                spec.uid
            )));
        }
        let keys = new_keys();
        store.insert(
            spec.uid.clone(),
            MockAccount {
                keys: keys.clone(),
                limits: spec.limits,
                suspended: false,
            },
        );
        Ok(StorageAccount {
            uid: spec.uid.clone(),
            keys,
        })
    }

    async fn set_limits(&self, uid: &str, limits: &StorageLimits) -> Result<(), IntegrationError> {
        self.check("set_limits")?;
        self.with(uid, |a| a.limits = *limits)
    }

    async fn suspend(&self, uid: &str) -> Result<(), IntegrationError> {
        self.check("suspend")?;
        self.with(uid, |a| a.suspended = true)
    }

    async fn unsuspend(&self, uid: &str) -> Result<(), IntegrationError> {
        self.check("unsuspend")?;
        self.with(uid, |a| a.suspended = false)
    }

    async fn terminate(&self, uid: &str) -> Result<(), IntegrationError> {
        self.check("terminate")?;
        self.lock()
            .remove(uid)
            .map(|_| ())
            .ok_or_else(|| IntegrationError::NotFound(format!("no storage account `{uid}`")))
    }

    async fn rotate_keys(&self, uid: &str) -> Result<StorageKeys, IntegrationError> {
        self.check("rotate_keys")?;
        let keys = new_keys();
        self.with(uid, |a| a.keys = keys.clone())?;
        Ok(keys)
    }

    async fn usage(&self, uid: &str) -> Result<StorageUsage, IntegrationError> {
        self.check("usage")?;
        // A stable made-up figure: a third of the quota, or 12 GiB.
        self.with(uid, |a| StorageUsage {
            collected_at: Utc::now(),
            bytes_used: a.limits.quota_bytes.map_or(12 << 30, |q| q / 3),
            objects: 1842,
            buckets: Some(2),
            limits: a.limits,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn account_lifecycle() {
        let s = MockStorage::new("unit-lifecycle");
        let spec = StorageAccountSpec {
            uid: "hos-abc".into(),
            display_name: "Ada".into(),
            limits: StorageLimits {
                quota_bytes: Some(3 << 30),
                max_buckets: Some(10),
            },
        };
        let acc = s.create_account(&spec).await.unwrap();
        assert!(matches!(
            s.create_account(&spec).await,
            Err(IntegrationError::Conflict(_))
        ));
        s.suspend("hos-abc").await.unwrap();
        assert_eq!(s.is_suspended("hos-abc"), Some(true));
        s.unsuspend("hos-abc").await.unwrap();
        let rotated = s.rotate_keys("hos-abc").await.unwrap();
        assert_ne!(rotated.access_key, acc.keys.access_key);
        assert_eq!(s.usage("hos-abc").await.unwrap().bytes_used, 1 << 30);
        s.terminate("hos-abc").await.unwrap();
        assert!(matches!(
            s.terminate("hos-abc").await,
            Err(IntegrationError::NotFound(_))
        ));
        assert!(matches!(
            s.clone().failing("usage").usage("x").await,
            Err(IntegrationError::Remote { .. })
        ));
    }
}
