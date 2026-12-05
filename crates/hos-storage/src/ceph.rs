//! Ceph Object Gateway (RGW) through its Admin Ops API.
//!
//! * Every call is a request under `/{admin}/…` on the gateway, signed with
//!   AWS Signature Version 4 by an RGW user that holds the capabilities
//!   `users=*` and `buckets=read`
//!   (`radosgw-admin caps add --uid=<admin> --caps="users=*;buckets=read"`).
//! * A HostingOS storage account is an RGW user with one S3 key pair and a
//!   user-level quota. Suspension is the user's `suspended` flag: every
//!   request with its keys is refused and the data stays.
//! * Termination removes the user with `purge-data`, which deletes all of
//!   its buckets and objects. On large accounts the gateway may take longer
//!   than the request timeout; the call is then repeated by the caller and
//!   ends with `NotFound` once the user is gone.
//!
//! Reference: <https://docs.ceph.com/en/latest/radosgw/adminops/>.

use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use hos_core::IntegrationError;
use hos_core::domain::IntegrationCategory;
use hos_core::integrations::storage::{
    StorageAccount, StorageAccountSpec, StorageEndpoint, StorageKeys, StorageLimits, StorageUsage,
};
use hos_core::integrations::{
    ConnectionInfo, FieldReader, FieldSpec, IntegrationDescriptor, ObjectStorage, kinds,
};
use hos_core::net::{
    BodyError, MAX_API_BODY, OutboundPolicy, outbound_error_in, read_body_limited,
};
use hos_core::secret::SecretString;
use reqwest::{Client, Method, StatusCode};
use serde_json::Value;
use url::Url;

use crate::sigv4;

const USER_AGENT: &str = concat!("HostingOS-hos-storage/", env!("CARGO_PKG_VERSION"));
const DEFAULT_REGION: &str = "us-east-1";
const DEFAULT_TIMEOUT_SECS: u64 = 60;
/// A uid no account can have ([`crate::valid_uid`]); looked up by the
/// connection test.
const PROBE_UID: &str = "hos.connection-test";

/// Admin form schema.
pub fn descriptor() -> IntegrationDescriptor {
    IntegrationDescriptor::new(
        kinds::CEPH_RGW,
        "Ceph Object Gateway (S3)",
        IntegrationCategory::Storage,
    )
    .description(
        "Opens one S3 account per service on a Ceph Object Gateway through its Admin Ops API. \
         The access key must belong to a gateway user with the capabilities users=* and \
         buckets=read.",
    )
    .docs_url("https://docs.ceph.com/en/latest/radosgw/adminops/")
    .config_field(
        FieldSpec::url("endpoint", "Gateway URL")
            .required()
            .placeholder("https://s3.example.com")
            .help("Address HostingOS reaches the gateway at"),
    )
    .config_field(
        FieldSpec::url("public_endpoint", "S3 address shown to clients")
            .placeholder("https://s3.example.com")
            .help("Leave empty when it is the gateway URL"),
    )
    .config_field(
        FieldSpec::text("region", "Region")
            .default_value(DEFAULT_REGION)
            .help("Region name clients configure their S3 tools with"),
    )
    .config_field(
        FieldSpec::text("admin_path", "Admin API path")
            .default_value("admin")
            .help("The gateway's rgw_admin_entry setting"),
    )
    .config_field(FieldSpec::text("access_key", "Admin access key").required())
    .config_field(
        FieldSpec::boolean("skip_tls_verify", "Do not verify the TLS certificate")
            .default_value(false),
    )
    .config_field(
        FieldSpec::number("timeout_secs", "Request timeout (seconds)")
            .default_value(DEFAULT_TIMEOUT_SECS),
    )
    .secret_field(FieldSpec::password("secret_key", "Admin secret key").required())
}

/// Ceph Object Gateway client.
pub struct CephRgw {
    client: Client,
    policy: OutboundPolicy,
    base: Url,
    host: String,
    admin_path: String,
    public: StorageEndpoint,
    access_key: String,
    secret_key: SecretString,
}

impl std::fmt::Debug for CephRgw {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CephRgw")
            .field("base", &self.base.as_str())
            .finish_non_exhaustive()
    }
}

struct Reply {
    status: StatusCode,
    body: String,
}

impl Reply {
    fn json(&self) -> Result<Value, IntegrationError> {
        serde_json::from_str(&self.body).map_err(|_| {
            IntegrationError::Transport(
                "ceph_rgw: the gateway's answer is not JSON; check the gateway URL and admin path"
                    .into(),
            )
        })
    }
}

fn trimmed(url: &Url) -> String {
    url.as_str().trim_end_matches('/').to_owned()
}

impl CephRgw {
    /// Builds the client under the process-wide outbound policy.
    pub fn from_config(config: &Value, secrets: &Value) -> Result<Self, IntegrationError> {
        Self::from_config_with_policy(config, secrets, OutboundPolicy::global())
    }

    /// [`from_config`](Self::from_config) with an explicit outbound policy.
    pub fn from_config_with_policy(
        config: &Value,
        secrets: &Value,
        policy: OutboundPolicy,
    ) -> Result<Self, IntegrationError> {
        let cfg = FieldReader::config(config);
        let sec = FieldReader::secrets(secrets);
        let base = cfg.url("endpoint")?;
        if base.path() != "/" || base.query().is_some() {
            return Err(IntegrationError::Config(
                "config.endpoint must be the gateway's address without a path".into(),
            ));
        }
        policy.check_url(&base)?;
        let host = match (base.host_str(), base.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_owned(),
            (None, _) => {
                return Err(IntegrationError::Config(
                    "config.endpoint has no host".into(),
                ));
            }
        };
        let admin_path = cfg.string_or("admin_path", "admin")?;
        let admin_path = admin_path.trim_matches('/').to_owned();
        if admin_path.is_empty()
            || !admin_path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(IntegrationError::Config(
                "config.admin_path must be a single path segment".into(),
            ));
        }
        let region = cfg.string_or("region", DEFAULT_REGION)?;
        let public_url = match cfg.opt_url("public_endpoint")? {
            Some(u) => trimmed(&u),
            None => trimmed(&base),
        };
        let timeout = Duration::from_secs(
            cfg.u64_or("timeout_secs", DEFAULT_TIMEOUT_SECS)?
                .clamp(5, 600),
        );
        let client = policy
            .client_builder()
            .user_agent(USER_AGENT)
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(10).min(timeout))
            .danger_accept_invalid_certs(cfg.bool_or("skip_tls_verify", false)?)
            .build()
            .map_err(|e| IntegrationError::Config(format!("cannot build HTTP client: {e}")))?;
        Ok(Self {
            client,
            policy,
            base,
            host,
            admin_path,
            public: StorageEndpoint {
                url: public_url,
                region,
            },
            access_key: cfg.str("access_key")?.to_owned(),
            secret_key: sec.secret("secret_key")?,
        })
    }

    fn scrub(&self, message: &str) -> String {
        let secret = self.secret_key.expose_str();
        let message = if secret.is_empty() {
            message.to_owned()
        } else {
            message.replace(secret, "***")
        };
        message.chars().take(400).collect()
    }

    /// Sends a signed Admin Ops request. HTTP statuses are left to the caller.
    async fn send(
        &self,
        method: Method,
        resource: &str,
        params: &[(&str, String)],
    ) -> Result<Reply, IntegrationError> {
        let path = format!("/{}/{resource}", self.admin_path);
        let mut all: Vec<(&str, String)> = params.to_vec();
        all.push(("format", "json".into()));
        let query = sigv4::canonical_query(&all);
        let signed = sigv4::sign(
            &sigv4::Request {
                method: method.as_str(),
                host: &self.host,
                path: &path,
                query: &query,
                body: b"",
            },
            &self.access_key,
            self.secret_key.expose_str(),
            &self.public.region,
            Utc::now(),
        );
        let mut url = self.base.clone();
        url.set_path(&path);
        url.set_query(Some(&query));
        self.policy.check_url(&url)?;
        let request = self
            .client
            .request(method, url)
            .header("x-amz-date", signed.date)
            .header("x-amz-content-sha256", signed.content_sha256)
            .header(reqwest::header::AUTHORIZATION, signed.authorization);
        let result = async {
            let resp = request.send().await?;
            let status = resp.status();
            let body = read_body_limited(resp, MAX_API_BODY).await?;
            Ok::<_, BodyError>(Reply {
                status,
                body: String::from_utf8_lossy(&body).into_owned(),
            })
        }
        .await;
        result.map_err(|e| match e {
            BodyError::TooLarge { .. } => {
                IntegrationError::Other("ceph_rgw: the gateway's answer is too large".into())
            }
            BodyError::Transport(err) => {
                let err = err.without_url();
                if let Some(refused) = outbound_error_in(&err) {
                    return refused.clone().into();
                }
                if err.is_timeout() {
                    return IntegrationError::Timeout;
                }
                let host = self.base.host_str().unwrap_or("the gateway");
                IntegrationError::Transport(
                    self.scrub(&format!("ceph_rgw: request to {host} failed: {err}")),
                )
            }
        })
    }

    /// Maps a failed reply to an error.
    fn failure(&self, reply: &Reply) -> IntegrationError {
        let code = serde_json::from_str::<Value>(&reply.body)
            .ok()
            .and_then(|v| v.get("Code").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default();
        let status = reply.status.as_u16();
        let message = if code.is_empty() {
            format!("the gateway returned HTTP {status}")
        } else {
            format!("the gateway returned HTTP {status}: {code}")
        };
        let message = self.scrub(&message);
        match code.as_str() {
            "NoSuchUser" | "NoSuchKey" | "NoSuchBucket" => IntegrationError::NotFound(message),
            "UserAlreadyExists" | "KeyExists" | "EmailExists" | "BucketAlreadyExists" => {
                IntegrationError::Conflict(message)
            }
            "AccessDenied" | "InvalidAccessKeyId" | "SignatureDoesNotMatch" => {
                IntegrationError::Auth(format!(
                    "{message}; check the admin keys and the user's capabilities (users=*, \
                     buckets=read)"
                ))
            }
            "RequestTimeTooSkewed" => IntegrationError::Auth(format!(
                "{message}; the clocks of this server and the gateway differ"
            )),
            _ => IntegrationError::from_http_status(status, message),
        }
    }

    async fn call(
        &self,
        method: Method,
        resource: &str,
        params: &[(&str, String)],
    ) -> Result<Reply, IntegrationError> {
        let reply = self.send(method, resource, params).await?;
        if reply.status.is_success() {
            Ok(reply)
        } else {
            Err(self.failure(&reply))
        }
    }

    async fn user_info(&self, uid: &str) -> Result<Value, IntegrationError> {
        self.call(Method::GET, "user", &[("uid", uid.to_owned())])
            .await?
            .json()
    }

    async fn set_suspended(&self, uid: &str, suspended: bool) -> Result<(), IntegrationError> {
        self.call(
            Method::POST,
            "user",
            &[
                ("uid", uid.to_owned()),
                ("suspended", suspended.to_string()),
            ],
        )
        .await
        .map(|_| ())
    }
}

/// S3 keys in a user document or a key list.
fn keys_of(value: &Value) -> Vec<StorageKeys> {
    let list = match value {
        Value::Array(a) => a.as_slice(),
        other => other
            .get("keys")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice),
    };
    list.iter()
        .filter_map(|k| {
            Some(StorageKeys {
                access_key: k.get("access_key")?.as_str()?.to_owned(),
                secret_key: SecretString::from(k.get("secret_key")?.as_str()?.to_owned()),
            })
        })
        .collect()
}

fn check_uid(uid: &str) -> Result<(), IntegrationError> {
    if crate::valid_uid(uid) {
        Ok(())
    } else {
        Err(IntegrationError::InvalidInput(format!(
            "`{uid}` is not a valid storage account name"
        )))
    }
}

#[async_trait]
impl ObjectStorage for CephRgw {
    fn kind(&self) -> &'static str {
        kinds::CEPH_RGW
    }

    async fn test_connection(&self) -> Result<ConnectionInfo, IntegrationError> {
        let reply = self
            .send(Method::GET, "user", &[("uid", PROBE_UID.to_owned())])
            .await?;
        // The probe user does not exist: "no such user" proves that the
        // keys are valid and may read users.
        match self.failure(&reply) {
            IntegrationError::NotFound(_) => Ok(ConnectionInfo {
                server_version: None,
                details: Some(format!("Admin API reachable at {}", self.host)),
            }),
            _ if reply.status.is_success() => Ok(ConnectionInfo::default()),
            e => Err(e),
        }
    }

    fn endpoint(&self) -> StorageEndpoint {
        self.public.clone()
    }

    async fn create_account(
        &self,
        spec: &StorageAccountSpec,
    ) -> Result<StorageAccount, IntegrationError> {
        check_uid(&spec.uid)?;
        let name: String = spec
            .display_name
            .chars()
            .filter(|c| !c.is_control())
            .take(120)
            .collect();
        let mut params = vec![
            ("uid", spec.uid.clone()),
            (
                "display-name",
                if name.trim().is_empty() {
                    spec.uid.clone()
                } else {
                    name
                },
            ),
            ("key-type", "s3".to_owned()),
            ("generate-key", "true".to_owned()),
        ];
        if let Some(n) = spec.limits.max_buckets {
            params.push(("max-buckets", n.to_string()));
        }
        let user = self.call(Method::PUT, "user", &params).await?.json()?;
        let keys = keys_of(&user).into_iter().next().ok_or_else(|| {
            IntegrationError::Other("ceph_rgw: the gateway created the user without a key".into())
        })?;
        self.set_limits(&spec.uid, &spec.limits).await?;
        Ok(StorageAccount {
            uid: spec.uid.clone(),
            keys,
        })
    }

    async fn set_limits(&self, uid: &str, limits: &StorageLimits) -> Result<(), IntegrationError> {
        check_uid(uid)?;
        let max_size_kb = limits
            .quota_bytes
            .map_or_else(|| "-1".to_owned(), |b| b.div_ceil(1024).to_string());
        self.call(
            Method::PUT,
            "user",
            &[
                ("quota", String::new()),
                ("uid", uid.to_owned()),
                ("quota-type", "user".to_owned()),
                ("max-size-kb", max_size_kb),
                ("max-objects", "-1".to_owned()),
                ("enabled", limits.quota_bytes.is_some().to_string()),
            ],
        )
        .await?;
        if let Some(n) = limits.max_buckets {
            self.call(
                Method::POST,
                "user",
                &[("uid", uid.to_owned()), ("max-buckets", n.to_string())],
            )
            .await?;
        }
        Ok(())
    }

    async fn suspend(&self, uid: &str) -> Result<(), IntegrationError> {
        check_uid(uid)?;
        self.set_suspended(uid, true).await
    }

    async fn unsuspend(&self, uid: &str) -> Result<(), IntegrationError> {
        check_uid(uid)?;
        self.set_suspended(uid, false).await
    }

    async fn terminate(&self, uid: &str) -> Result<(), IntegrationError> {
        check_uid(uid)?;
        self.call(
            Method::DELETE,
            "user",
            &[("uid", uid.to_owned()), ("purge-data", "true".to_owned())],
        )
        .await
        .map(|_| ())
    }

    async fn rotate_keys(&self, uid: &str) -> Result<StorageKeys, IntegrationError> {
        check_uid(uid)?;
        let old: Vec<String> = keys_of(&self.user_info(uid).await?)
            .into_iter()
            .map(|k| k.access_key)
            .collect();
        let after = self
            .call(
                Method::PUT,
                "user",
                &[
                    ("key", String::new()),
                    ("uid", uid.to_owned()),
                    ("key-type", "s3".to_owned()),
                    ("generate-key", "true".to_owned()),
                ],
            )
            .await?
            .json()?;
        let new = keys_of(&after)
            .into_iter()
            .find(|k| !old.contains(&k.access_key))
            .ok_or_else(|| {
                IntegrationError::Other("ceph_rgw: the gateway did not return a new key".into())
            })?;
        for access_key in old {
            let removed = self
                .call(
                    Method::DELETE,
                    "user",
                    &[
                        ("key", String::new()),
                        ("uid", uid.to_owned()),
                        ("access-key", access_key),
                    ],
                )
                .await;
            match removed {
                Ok(_) | Err(IntegrationError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(new)
    }

    async fn usage(&self, uid: &str) -> Result<StorageUsage, IntegrationError> {
        check_uid(uid)?;
        let user = self
            .call(
                Method::GET,
                "user",
                &[
                    ("uid", uid.to_owned()),
                    ("stats", "true".to_owned()),
                    ("sync", "true".to_owned()),
                ],
            )
            .await?
            .json()?;
        let stat = |key: &str| {
            user.pointer(&format!("/stats/{key}"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        };
        let quota = user.get("user_quota");
        let quota_bytes = quota
            .filter(|q| q.get("enabled").and_then(Value::as_bool) == Some(true))
            .and_then(|q| {
                q.get("max_size")
                    .and_then(Value::as_i64)
                    .filter(|v| *v >= 0)
                    .or_else(|| {
                        q.get("max_size_kb")
                            .and_then(Value::as_i64)
                            .filter(|v| *v >= 0)
                            .map(|kb| kb.saturating_mul(1024))
                    })
            })
            .and_then(|v| u64::try_from(v).ok());
        let buckets = match self
            .call(Method::GET, "bucket", &[("uid", uid.to_owned())])
            .await
        {
            Ok(r) => r.json()?.as_array().map(|a| a.len() as u64),
            Err(_) => None,
        };
        Ok(StorageUsage {
            collected_at: Utc::now(),
            bytes_used: stat("size_actual").max(stat("size")),
            objects: stat("num_objects"),
            buckets,
            limits: StorageLimits {
                quota_bytes,
                max_buckets: user
                    .get("max_buckets")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok()),
            },
        })
    }
}
