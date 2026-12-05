//! Object storage sold as a service: an S3-compatible store on which every
//! service is one account (a storage user with its own access keys and a
//! quota).
//!
//! The adapter talks to the store's administration API only. Clients use
//! the store directly with the S3 endpoint and the keys of their account;
//! HostingOS never proxies object traffic.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::ConnectionInfo;
use crate::error::IntegrationError;
use crate::secret::SecretString;

/// What a new storage account is created with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageAccountSpec {
    /// Account id on the store: lowercase letters, digits and `-`.
    pub uid: String,
    /// Name shown in the store's own tools.
    pub display_name: String,
    /// Limits of the account.
    pub limits: StorageLimits,
}

/// Limits of a storage account. `None` = unlimited.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageLimits {
    /// Stored bytes.
    pub quota_bytes: Option<u64>,
    /// Number of buckets.
    pub max_buckets: Option<u32>,
}

/// An S3 key pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageKeys {
    /// Access key id.
    pub access_key: String,
    /// Secret access key.
    pub secret_key: SecretString,
}

/// Result of [`ObjectStorage::create_account`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageAccount {
    /// Account id on the store.
    pub uid: String,
    /// The account's key pair.
    pub keys: StorageKeys,
}

/// What clients connect to.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageEndpoint {
    /// S3 endpoint URL, e.g. `https://s3.example.com`.
    pub url: String,
    /// Region name S3 tools should be configured with.
    pub region: String,
}

/// Usage of a storage account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageUsage {
    /// Sample time.
    pub collected_at: DateTime<Utc>,
    /// Stored bytes.
    pub bytes_used: u64,
    /// Stored objects.
    pub objects: u64,
    /// Buckets owned by the account, when the store reports it.
    #[serde(default)]
    pub buckets: Option<u64>,
    /// Limits in effect.
    #[serde(default)]
    pub limits: StorageLimits,
}

/// An S3-compatible object store that accounts are provisioned on.
#[async_trait]
pub trait ObjectStorage: Send + Sync {
    /// The integration kind (e.g. [`kinds::CEPH_RGW`](super::kinds::CEPH_RGW)).
    fn kind(&self) -> &'static str;

    /// Verifies credentials and reachability.
    async fn test_connection(&self) -> Result<ConnectionInfo, IntegrationError>;

    /// The endpoint clients use.
    fn endpoint(&self) -> StorageEndpoint;

    /// Creates an account with one key pair. An existing `uid` →
    /// [`IntegrationError::Conflict`].
    async fn create_account(
        &self,
        spec: &StorageAccountSpec,
    ) -> Result<StorageAccount, IntegrationError>;

    /// Applies limits to an account.
    async fn set_limits(&self, uid: &str, limits: &StorageLimits) -> Result<(), IntegrationError>;

    /// Blocks every request made with the account's keys; data is kept.
    async fn suspend(&self, uid: &str) -> Result<(), IntegrationError>;

    /// Lifts a suspension.
    async fn unsuspend(&self, uid: &str) -> Result<(), IntegrationError>;

    /// Deletes the account with all of its buckets and objects.
    async fn terminate(&self, uid: &str) -> Result<(), IntegrationError>;

    /// Replaces the account's keys with a new pair; the old keys stop
    /// working.
    async fn rotate_keys(&self, uid: &str) -> Result<StorageKeys, IntegrationError>;

    /// Current usage.
    async fn usage(&self, uid: &str) -> Result<StorageUsage, IntegrationError>;
}
