//! Text messages (`sms` category): one-time sign-in codes.

use async_trait::async_trait;

use super::ConnectionInfo;
use crate::error::IntegrationError;

/// An SMS provider.
#[async_trait]
pub trait SmsSender: Send + Sync {
    /// `integrations.kind`.
    fn kind(&self) -> &'static str;

    /// Checks the credentials and the sender name; sends nothing.
    async fn test_connection(&self) -> Result<ConnectionInfo, IntegrationError>;

    /// The form of `phone` this provider sends to, `None` when it cannot
    /// reach the number (foreign or landline numbers, typing errors).
    fn recipient(&self, phone: &str) -> Option<String>;

    /// Sends a one-time code message to a number from
    /// [`recipient`](Self::recipient). Never retried here: the provider may
    /// have sent the message although the call failed.
    async fn send_code(&self, recipient: &str, text: &str) -> Result<(), IntegrationError>;
}
