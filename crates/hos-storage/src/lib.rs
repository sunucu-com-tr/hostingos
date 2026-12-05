//! [`ObjectStorage`] implementations: S3-compatible stores on which
//! HostingOS provisions one account per object-storage service.
//!
//! | Kind | Store |
//! |---|---|
//! | `ceph_rgw` | Ceph Object Gateway, through its Admin Ops API |
//! | `mock` | in-memory store for demos and tests |

#![forbid(unsafe_code)]

use std::sync::Arc;

use hos_core::IntegrationError;
use hos_core::integrations::{IntegrationDescriptor, ObjectStorage, kinds};
use hos_core::net::OutboundPolicy;
use serde_json::Value;

pub mod ceph;
pub mod mock;
mod sigv4;

/// `integrations.kind` of the simulated store ([`mock`]).
pub const MOCK: &str = mock::KIND;

/// Every storage kind this crate can build.
pub const SUPPORTED_KINDS: &[&str] = &[kinds::CEPH_RGW, MOCK];

/// Builds a storage client from an `integrations` row under the
/// process-wide outbound policy.
pub fn build(
    kind: &str,
    config: &Value,
    secrets: &Value,
) -> Result<Arc<dyn ObjectStorage>, IntegrationError> {
    build_with_policy(kind, config, secrets, OutboundPolicy::global())
}

/// [`build`] with an explicit outbound policy.
pub fn build_with_policy(
    kind: &str,
    config: &Value,
    secrets: &Value,
    policy: OutboundPolicy,
) -> Result<Arc<dyn ObjectStorage>, IntegrationError> {
    let descriptor = descriptor(kind)
        .ok_or_else(|| IntegrationError::Config(format!("unknown storage kind `{kind}`")))?;
    descriptor.validate(config, secrets)?;
    Ok(match kind {
        kinds::CEPH_RGW => Arc::new(ceph::CephRgw::from_config_with_policy(
            config, secrets, policy,
        )?),
        _ => Arc::new(mock::MockStorage::from_config(config)?),
    })
}

/// Admin form schemas of every storage kind.
pub fn descriptors() -> Vec<IntegrationDescriptor> {
    vec![ceph::descriptor(), mock::descriptor()]
}

/// Schema of one kind.
pub fn descriptor(kind: &str) -> Option<IntegrationDescriptor> {
    descriptors().into_iter().find(|d| d.kind == kind)
}

/// Whether `uid` is a valid storage account id: 3-48 lowercase letters,
/// digits or `-`, starting with a letter.
pub fn valid_uid(uid: &str) -> bool {
    (3..=48).contains(&uid.len())
        && uid.starts_with(|c: char| c.is_ascii_lowercase())
        && uid
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use hos_core::domain::IntegrationCategory;
    use serde_json::json;

    #[test]
    fn descriptors_cover_every_kind() {
        let ds = descriptors();
        assert_eq!(ds.len(), SUPPORTED_KINDS.len());
        for kind in SUPPORTED_KINDS {
            let d = descriptor(kind).unwrap();
            assert_eq!(d.category, IntegrationCategory::Storage);
            for f in &d.config_fields {
                assert!(f.key != "secret_key", "{kind}: secret_key must be a secret");
            }
        }
    }

    #[test]
    fn build_checks_the_settings() {
        assert!(matches!(
            build("minio", &json!({}), &json!({})),
            Err(IntegrationError::Config(_))
        ));
        assert!(matches!(
            build(kinds::CEPH_RGW, &json!({}), &json!({})),
            Err(IntegrationError::Config(_))
        ));
        let s = build(
            kinds::CEPH_RGW,
            &json!({"endpoint": "https://s3.example.com", "access_key": "AK"}),
            &json!({"secret_key": "SK"}),
        )
        .unwrap();
        assert_eq!(s.kind(), kinds::CEPH_RGW);
        assert_eq!(s.endpoint().url, "https://s3.example.com");
        assert_eq!(build(MOCK, &json!({}), &json!({})).unwrap().kind(), MOCK);
    }

    #[test]
    fn uids() {
        assert!(valid_uid("hos-1a2b3c"));
        assert!(!valid_uid("ab"));
        assert!(!valid_uid("1abc"));
        assert!(!valid_uid("Abc"));
        assert!(!valid_uid("a$b"));
    }
}
