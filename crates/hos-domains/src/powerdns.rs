//! [`DnsServer`] on the HTTP API of a PowerDNS Authoritative Server
//! (`/api/v1`, 4.x and later).
//!
//! Only PTR records are written, one RRset per call, and only into a reverse
//! zone the server already has.

use std::fmt::Write as _;
use std::net::IpAddr;
use std::time::Duration;

use async_trait::async_trait;
use hos_core::IntegrationError;
use hos_core::domain::IntegrationCategory;
use hos_core::integrations::dns::DnsServer;
use hos_core::integrations::{
    ConnectionInfo, FieldReader, FieldSpec, IntegrationDescriptor, kinds,
};
use hos_core::net::{OutboundPolicy, read_body_limited};
use hos_core::secret::SecretString;
use reqwest::Method;
use reqwest::header::HeaderValue;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::http::{USER_AGENT, status_error};

const DEFAULT_TTL: u64 = 3600;

/// Admin form of the `powerdns` kind.
pub fn descriptor() -> IntegrationDescriptor {
    IntegrationDescriptor::new(
        kinds::POWERDNS,
        "PowerDNS (reverse DNS)",
        IntegrationCategory::Dns,
    )
    .description(
        "HTTP API of a PowerDNS Authoritative Server that hosts the reverse zones of your IP \
         blocks. Clients then set the reverse DNS of their servers themselves; a record is \
         removed when the address is released.",
    )
    .docs_url("https://doc.powerdns.com/authoritative/http-api/")
    .config_field(
        FieldSpec::url("api_url", "API address")
            .required()
            .placeholder("https://ns1.example.com:8443"),
    )
    .config_field(
        FieldSpec::text("server_id", "Server id")
            .default_value("localhost")
            .help("PowerDNS always uses localhost."),
    )
    .config_field(FieldSpec::number("ttl", "TTL of the records (seconds)").default_value(3600))
    .config_field(
        FieldSpec::boolean("skip_tls_verify", "Skip TLS certificate verification")
            .default_value(false)
            .help("Only for a self-signed certificate on your own network."),
    )
    .secret_field(FieldSpec::password("api_key", "API key").required())
}

/// See the [module docs](self).
pub struct PowerDns {
    client: reqwest::Client,
    policy: OutboundPolicy,
    base: Url,
    server_id: String,
    ttl: u64,
    api_key: SecretString,
}

#[derive(Debug, Deserialize)]
struct Zone {
    id: String,
    name: String,
}

impl PowerDns {
    /// Builds the client from an `integrations` row.
    pub fn from_config_with_policy(
        config: &Value,
        secrets: &Value,
        policy: OutboundPolicy,
    ) -> Result<Self, IntegrationError> {
        let cfg = FieldReader::config(config);
        let mut builder = policy
            .client_builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(8));
        if cfg.bool_or("skip_tls_verify", false)? {
            builder = builder
                .tls_danger_accept_invalid_certs(true)
                .tls_danger_accept_invalid_hostnames(true);
        }
        let base = cfg.url("api_url")?;
        policy.check_url(&base)?;
        Ok(Self {
            client: builder
                .build()
                .map_err(|e| IntegrationError::Config(format!("cannot build HTTP client: {e}")))?,
            policy,
            base,
            server_id: cfg.string_or("server_id", "localhost")?,
            ttl: cfg.u64_or("ttl", DEFAULT_TTL)?.clamp(60, 86_400),
            api_key: FieldReader::secrets(secrets).secret("api_key")?,
        })
    }

    async fn call(
        &self,
        method: Method,
        path: &[&str],
        body: Option<&Value>,
    ) -> Result<String, IntegrationError> {
        let mut url = self.base.clone();
        url.set_query(None);
        url.path_segments_mut()
            .map_err(|()| IntegrationError::Config("api_url cannot be a base URL".into()))?
            .pop_if_empty()
            .extend(["api", "v1", "servers", &self.server_id])
            .extend(path);
        self.policy.check_url(&url)?;
        let mut key = HeaderValue::from_str(self.api_key.expose_str())
            .map_err(|_| IntegrationError::Config("the API key has invalid characters".into()))?;
        key.set_sensitive(true);
        let mut request = self.client.request(method, url).header("X-API-Key", key);
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(transport)?;
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = read_body_limited(response, hos_core::net::MAX_API_BODY)
            .await
            .map_err(|_| IntegrationError::Transport("powerdns: unreadable answer".into()))?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if status.is_success() {
            return Ok(text);
        }
        let message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("error")?.as_str().map(str::to_owned))
            .unwrap_or_default();
        Err(status_error(status.as_u16(), &headers, message))
    }

    async fn zones(&self) -> Result<Vec<Zone>, IntegrationError> {
        serde_json::from_str(&self.call(Method::GET, &["zones"], None).await?)
            .map_err(|_| IntegrationError::Transport("powerdns: unexpected zone list".into()))
    }
}

fn transport(e: reqwest::Error) -> IntegrationError {
    if e.is_timeout() {
        IntegrationError::Timeout
    } else {
        IntegrationError::Transport(format!("powerdns: {}", e.without_url()))
    }
}

/// `38.196.15.185.in-addr.arpa.` / nibbles below `ip6.arpa.`.
fn reverse_name(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, d] = v4.octets();
            format!("{d}.{c}.{b}.{a}.in-addr.arpa.")
        }
        IpAddr::V6(v6) => {
            let mut out = String::with_capacity(73);
            for byte in v6.octets().iter().rev() {
                let _ = write!(out, "{:x}.{:x}.", byte & 0xf, byte >> 4);
            }
            out.push_str("ip6.arpa.");
            out
        }
    }
}

/// The most specific zone that contains `name`.
fn zone_of<'a>(zones: &'a [Zone], name: &str) -> Option<&'a Zone> {
    zones
        .iter()
        .filter(|z| {
            name.strip_suffix(z.name.to_ascii_lowercase().as_str())
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        })
        .max_by_key(|z| z.name.len())
}

#[async_trait]
impl DnsServer for PowerDns {
    fn kind(&self) -> &'static str {
        kinds::POWERDNS
    }

    async fn test_connection(&self) -> Result<ConnectionInfo, IntegrationError> {
        let zones = self.zones().await?;
        let reverse = zones
            .iter()
            .filter(|z| z.name.trim_end_matches('.').ends_with(".arpa"))
            .count();
        if reverse == 0 {
            return Err(IntegrationError::Config(
                "the server has no reverse zone (in-addr.arpa / ip6.arpa)".into(),
            ));
        }
        Ok(ConnectionInfo {
            details: Some(format!("{reverse} reverse zone(s)")),
            ..ConnectionInfo::default()
        })
    }

    async fn set_ptr(&self, ip: IpAddr, host: Option<&str>) -> Result<(), IntegrationError> {
        let name = reverse_name(ip);
        let zones = self.zones().await?;
        let zone = zone_of(&zones, &name).ok_or_else(|| {
            IntegrationError::NotFound(format!("the name server has no reverse zone for {ip}"))
        })?;
        let rrset = match host {
            Some(host) => json!({
                "name": name, "type": "PTR", "ttl": self.ttl, "changetype": "REPLACE",
                "records": [{"content": format!("{}.", host.trim_end_matches('.')), "disabled": false}],
            }),
            None => json!({"name": name, "type": "PTR", "changetype": "DELETE"}),
        };
        self.call(
            Method::PATCH,
            &["zones", &zone.id],
            Some(&json!({ "rrsets": [rrset] })),
        )
        .await?;
        // Secondaries pick the change up now instead of at the next check.
        if let Err(e) = self
            .call(Method::PUT, &["zones", &zone.id, "notify"], None)
            .await
        {
            tracing::debug!(zone = %zone.name, error = %e, "powerdns: notify not sent");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn server(mock: &MockServer) -> PowerDns {
        PowerDns::from_config_with_policy(
            &json!({"api_url": mock.uri()}),
            &json!({"api_key": "k-123456"}),
            OutboundPolicy::Unrestricted,
        )
        .unwrap()
    }

    async fn zones(mock: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/api/v1/servers/localhost/zones"))
            .and(header("x-api-key", "k-123456"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "185.in-addr.arpa.", "name": "185.in-addr.arpa."},
                {"id": "96.15.185.in-addr.arpa.", "name": "96.15.185.in-addr.arpa."},
                {"id": "196.15.185.in-addr.arpa.", "name": "196.15.185.in-addr.arpa."},
            ])))
            .mount(mock)
            .await;
    }

    #[test]
    fn reverse_names() {
        assert_eq!(
            reverse_name("185.15.196.38".parse().unwrap()),
            "38.196.15.185.in-addr.arpa."
        );
        assert_eq!(
            reverse_name("2001:db8::1".parse().unwrap()),
            "1.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.0.8.b.d.0.1.0.0.2.ip6.arpa."
        );
    }

    #[tokio::test]
    async fn sets_and_removes_in_the_most_specific_zone() {
        let mock = MockServer::start().await;
        zones(&mock).await;
        let zone = "/api/v1/servers/localhost/zones/196.15.185.in-addr.arpa.";
        Mock::given(method("PATCH"))
            .and(path(zone))
            .and(body_json(json!({"rrsets": [{
                "name": "38.196.15.185.in-addr.arpa.", "type": "PTR", "ttl": 3600,
                "changetype": "REPLACE",
                "records": [{"content": "mail.example.com.", "disabled": false}],
            }]})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("PATCH"))
            .and(path(zone))
            .and(body_json(json!({"rrsets": [{
                "name": "38.196.15.185.in-addr.arpa.", "type": "PTR", "changetype": "DELETE",
            }]})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&mock)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("{zone}/notify")))
            .respond_with(ResponseTemplate::new(200))
            .expect(2)
            .mount(&mock)
            .await;
        let s = server(&mock);
        let ip = "185.15.196.38".parse().unwrap();
        s.set_ptr(ip, Some("mail.example.com")).await.unwrap();
        s.set_ptr(ip, None).await.unwrap();
        assert!(s.test_connection().await.is_ok());
        assert!(matches!(
            s.set_ptr("10.0.0.1".parse().unwrap(), None).await,
            Err(IntegrationError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn a_wrong_key_is_an_auth_error() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .mount(&mock)
            .await;
        assert!(matches!(
            server(&mock).test_connection().await,
            Err(IntegrationError::Auth(_))
        ));
    }
}
