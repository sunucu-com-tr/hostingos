//! [`SmsSender`] on the Netgsm OTP API
//! (<https://api-docs.netgsm.com.tr/sms/>).
//!
//! `POST /auth/v3/token` exchanges the API user's name and password for a
//! bearer token (24 h, kept in memory), `POST /sms/v3/send/otp` sends one
//! message to a Turkish mobile number.

use std::time::{Duration, Instant};

use hos_core::async_trait;
use hos_core::domain::IntegrationCategory;
use hos_core::error::IntegrationError;
use hos_core::integrations::{
    ConnectionInfo, FieldReader, FieldSpec, IntegrationDescriptor, SmsSender,
};
use hos_core::net::OutboundPolicy;
use hos_core::secret::SecretString;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::common::{self, error_from_response, json_body};
use crate::kinds;

/// API host.
pub const DEFAULT_BASE_URL: &str = "https://ext-api.netgsm.com.tr";
/// Longest message with an alphanumeric sender name (always a single SMS).
pub const MAX_TEXT: usize = 155;
const TIMEOUT: Duration = Duration::from_secs(10);
/// A token is replaced this long before it expires.
const TOKEN_MARGIN: u64 = 300;

/// Admin form of the `netgsm` kind.
pub fn descriptor() -> IntegrationDescriptor {
    IntegrationDescriptor::new(kinds::NETGSM, "Netgsm", IntegrationCategory::Sms)
        .description(
            "Sends sign-in codes by SMS to Turkish mobile numbers. Create an API sub-user with \
             SMS permission in the Netgsm portal, allow the IP address of this server there and \
             buy an OTP SMS package.",
        )
        .docs_url("https://api-docs.netgsm.com.tr/sms/")
        .config_field(FieldSpec::text("username", "API user name").required())
        .config_field(
            FieldSpec::text("sender", "Sender name")
                .required()
                .help("Exactly as approved in your Netgsm account."),
        )
        .secret_field(FieldSpec::password("password", "API password").required())
}

/// See the [module docs](self).
pub struct Netgsm {
    client: reqwest::Client,
    policy: OutboundPolicy,
    base: String,
    username: String,
    sender: String,
    password: SecretString,
    token: Mutex<Option<(SecretString, Instant)>>,
}

impl Netgsm {
    /// Builds the client from an `integrations` row.
    pub fn from_config_with_policy(
        config: &Value,
        secrets: &Value,
        policy: OutboundPolicy,
    ) -> Result<Self, IntegrationError> {
        let cfg = FieldReader::config(config);
        Ok(Self {
            client: common::http_client(TIMEOUT, policy)?,
            policy,
            base: DEFAULT_BASE_URL.to_owned(),
            username: cfg.str("username")?.trim().to_owned(),
            sender: cfg.str("sender")?.trim().to_owned(),
            password: FieldReader::secrets(secrets).secret("password")?,
            token: Mutex::new(None),
        })
    }

    /// Overrides the API host (tests).
    #[must_use]
    pub fn with_base_url(mut self, base: &str) -> Self {
        base.trim_end_matches('/').clone_into(&mut self.base);
        self
    }

    async fn login(&self) -> Result<(SecretString, Instant), IntegrationError> {
        let request = self
            .client
            .post(format!("{}/auth/v3/token", self.base))
            .json(&json!({
                "username": self.username,
                "password": self.password.expose_str(),
                "scope": "sms",
            }));
        let response = common::send(&self.client, self.policy, request).await?;
        if !response.status().is_success() {
            return Err(error_from_response(response, extract_error).await);
        }
        let body = json_body(response).await?;
        let token = body
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| IntegrationError::Transport("netgsm: no token in the answer".into()))?;
        let lifetime = body
            .get("expires_in")
            .and_then(Value::as_u64)
            .unwrap_or(3600)
            .min(86_400)
            .saturating_sub(TOKEN_MARGIN);
        Ok((
            SecretString::from(token),
            Instant::now() + Duration::from_secs(lifetime),
        ))
    }

    async fn token(&self, renew: bool) -> Result<SecretString, IntegrationError> {
        let mut held = self.token.lock().await;
        if !renew
            && let Some((token, until)) = held.as_ref()
            && *until > Instant::now()
        {
            return Ok(token.clone());
        }
        *held = None;
        let fresh = self.login().await?;
        let token = fresh.0.clone();
        *held = Some(fresh);
        Ok(token)
    }

    /// Calls the SMS API. Only a refused token (nothing was done) is retried,
    /// once, with a new one.
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value, IntegrationError> {
        let mut renew = false;
        loop {
            let token = self.token(renew).await?;
            let mut request = self
                .client
                .request(method.clone(), format!("{}/sms/v3{path}", self.base))
                .bearer_auth(token.expose_str());
            if let Some(body) = body {
                request = request.json(body);
            }
            let response = common::send(&self.client, self.policy, request).await?;
            if response.status() == StatusCode::UNAUTHORIZED && !renew {
                renew = true;
                continue;
            }
            if !response.status().is_success() {
                return Err(error_from_response(response, extract_error).await);
            }
            return json_body(response).await;
        }
    }
}

/// `{code, message}` of the SMS API, `{error, …}` of the token endpoint.
fn extract_error(v: &Value) -> (Option<String>, Option<String>) {
    let text = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
    (
        text("code").or_else(|| text("error")),
        text("message").or_else(|| text("error_description")),
    )
}

/// `integrations.kind` of [`MockSms`].
pub const MOCK: &str = "mock";

/// The `mock` SMS provider (demos and tests): sends nothing and fails for
/// numbers ending in `0000`.
#[derive(Debug, Clone, Copy, Default)]
pub struct MockSms;

#[async_trait]
impl SmsSender for MockSms {
    fn kind(&self) -> &'static str {
        MOCK
    }

    async fn test_connection(&self) -> Result<ConnectionInfo, IntegrationError> {
        Ok(ConnectionInfo::default())
    }

    fn recipient(&self, phone: &str) -> Option<String> {
        turkish_mobile(phone)
    }

    async fn send_code(&self, recipient: &str, _text: &str) -> Result<(), IntegrationError> {
        if recipient.ends_with("0000") {
            return Err(IntegrationError::Transport("mock failure".into()));
        }
        Ok(())
    }
}

/// `+905XXXXXXXXX` from the ways a Turkish mobile number is usually typed.
fn turkish_mobile(phone: &str) -> Option<String> {
    let phone = phone.trim();
    if phone
        .chars()
        .any(|c| !(c.is_ascii_digit() || c.is_whitespace() || "+-.()/".contains(c)))
    {
        return None;
    }
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    let national = match digits.len() {
        10 if !phone.starts_with('+') => digits.as_str(),
        11 if !phone.starts_with('+') => digits.strip_prefix('0')?,
        12 => digits.strip_prefix("90")?,
        // `+90 0532 …`
        13 => digits.strip_prefix("900")?,
        14 => digits.strip_prefix("0090")?,
        _ => return None,
    };
    national.starts_with('5').then(|| format!("+90{national}"))
}

/// Netgsm sends Latin letters only; done here so the length is known.
fn latin(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'ç' => 'c',
            'ğ' => 'g',
            'ı' => 'i',
            'ö' => 'o',
            'ş' => 's',
            'ü' => 'u',
            'Ç' => 'C',
            'Ğ' => 'G',
            'İ' => 'I',
            'Ö' => 'O',
            'Ş' => 'S',
            'Ü' => 'U',
            c if c.is_ascii_graphic() => c,
            _ => ' ',
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[async_trait]
impl SmsSender for Netgsm {
    fn kind(&self) -> &'static str {
        kinds::NETGSM
    }

    async fn test_connection(&self) -> Result<ConnectionInfo, IntegrationError> {
        let answer = self.call(Method::GET, "/senders", None).await?;
        let senders = answer
            .get("senders")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let name = |s: &Value| s.get("name").and_then(Value::as_str).map(str::to_owned);
        let Some(sender) = senders
            .iter()
            .find(|s| name(s).is_some_and(|n| n.eq_ignore_ascii_case(&self.sender)))
        else {
            let known: Vec<String> = senders.iter().filter_map(name).collect();
            return Err(IntegrationError::Config(format!(
                "the sender name {:?} is not registered in the Netgsm account (registered: {})",
                self.sender,
                if known.is_empty() {
                    "none".to_owned()
                } else {
                    known.join(", ")
                }
            )));
        };
        if sender.get("usable").and_then(Value::as_bool) == Some(false) {
            return Err(IntegrationError::Config(format!(
                "Netgsm does not accept messages from {:?}: {}",
                self.sender,
                sender
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("no reason given")
            )));
        }
        Ok(ConnectionInfo::default())
    }

    fn recipient(&self, phone: &str) -> Option<String> {
        turkish_mobile(phone)
    }

    async fn send_code(&self, recipient: &str, text: &str) -> Result<(), IntegrationError> {
        let text = latin(text);
        if text.is_empty() || text.len() > MAX_TEXT {
            return Err(IntegrationError::InvalidInput(format!(
                "a one-time code message has 1 to {MAX_TEXT} characters"
            )));
        }
        let recipient = turkish_mobile(recipient)
            .ok_or_else(|| IntegrationError::InvalidInput("not a Turkish mobile number".into()))?;
        self.call(
            Method::POST,
            "/send/otp",
            Some(&json!({
                "sender": self.sender,
                "text": text,
                "recipient": recipient,
                "appName": "HostingOS",
            })),
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{bearer_token, body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn sender(server: &MockServer) -> Netgsm {
        Netgsm::from_config_with_policy(
            &json!({"username": "8500000000", "sender": "ACME"}),
            &json!({"password": "not-a-real-one"}),
            OutboundPolicy::Unrestricted,
        )
        .unwrap()
        .with_base_url(&server.uri())
    }

    async fn token(server: &MockServer, value: &str, times: u64) {
        Mock::given(method("POST"))
            .and(path("/auth/v3/token"))
            .and(body_partial_json(json!({"scope": "sms"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"access_token": value, "expires_in": 86400})),
            )
            .up_to_n_times(times)
            .expect(times)
            .mount(server)
            .await;
    }

    #[test]
    fn numbers() {
        for ok in [
            "5321234567",
            "0532 123 45 67",
            "+90 (532) 123-45-67",
            "+90.5321234567",
            "905321234567",
            "00905321234567",
            "+90 0532 123 45 67",
        ] {
            assert_eq!(turkish_mobile(ok).as_deref(), Some("+905321234567"), "{ok}");
        }
        for bad in [
            "",
            "0212 123 45 67",
            "+90 212 123 45 67",
            "+1 532 123 4567",
            "+44 7911 123456",
            "532123456",
            "0532 123 45 67 dahili 3",
        ] {
            assert_eq!(turkish_mobile(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn sends_with_one_login_and_latin_letters() {
        let server = MockServer::start().await;
        token(&server, "t1", 1).await;
        Mock::given(method("POST"))
            .and(path("/sms/v3/send/otp"))
            .and(bearer_token("t1"))
            .and(body_partial_json(json!({
                "sender": "ACME", "recipient": "+905321234567", "text": "Giris kodunuz: 123456",
            })))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({"jobId": "1"})))
            .expect(2)
            .mount(&server)
            .await;
        let s = sender(&server);
        for _ in 0..2 {
            s.send_code("+905321234567", "Giriş  kodunuz: 123456")
                .await
                .unwrap();
        }
        assert!(
            s.send_code("+905321234567", &"a".repeat(156))
                .await
                .is_err()
        );
        assert!(s.send_code("+902121234567", "x").await.is_err());
    }

    #[tokio::test]
    async fn a_refused_token_is_renewed_once() {
        let server = MockServer::start().await;
        token(&server, "old", 1).await;
        token(&server, "new", 1).await;
        Mock::given(method("POST"))
            .and(bearer_token("old"))
            .respond_with(
                ResponseTemplate::new(401).set_body_json(json!({"code": "UNAUTHENTICATED"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(bearer_token("new"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({"jobId": "1"})))
            .expect(1)
            .mount(&server)
            .await;
        sender(&server)
            .send_code("+905321234567", "x")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_failed_send_is_not_repeated() {
        let server = MockServer::start().await;
        token(&server, "t1", 1).await;
        Mock::given(method("POST"))
            .and(path("/sms/v3/send/otp"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;
        assert!(
            sender(&server)
                .send_code("+905321234567", "x")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn connection_test_checks_the_sender_name() {
        for (senders, ok) in [
            (json!([{"name": "Acme", "usable": true}]), true),
            (
                json!([{"name": "ACME", "usable": false, "reason": "ROUTING_CODE_MISSING"}]),
                false,
            ),
            (json!([{"name": "OTHER", "usable": true}]), false),
            (json!([]), false),
        ] {
            let server = MockServer::start().await;
            token(&server, "t1", 1).await;
            Mock::given(method("GET"))
                .and(path("/sms/v3/senders"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"senders": senders})))
                .mount(&server)
                .await;
            assert_eq!(sender(&server).test_connection().await.is_ok(), ok);
        }
    }
}
