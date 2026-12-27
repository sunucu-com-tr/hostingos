//! Authoritative name server HostingOS publishes reverse DNS (PTR) records
//! on, for hypervisors without a reverse DNS API of their own.

use std::net::IpAddr;

use async_trait::async_trait;

use super::ConnectionInfo;
use crate::error::IntegrationError;

/// A name server with an API (`dns` category).
#[async_trait]
pub trait DnsServer: Send + Sync {
    /// `integrations.kind`.
    fn kind(&self) -> &'static str;

    /// Checks the address and the credentials.
    async fn test_connection(&self) -> Result<ConnectionInfo, IntegrationError>;

    /// Replaces every PTR record of `ip` with `host`, or removes them
    /// (`None`; nothing to remove is not an error). `NotFound`: the server
    /// has no reverse zone for the address.
    async fn set_ptr(&self, ip: IpAddr, host: Option<&str>) -> Result<(), IntegrationError>;
}
