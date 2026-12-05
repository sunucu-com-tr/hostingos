//! AWS Signature Version 4 for the `s3` service, as the Ceph Object
//! Gateway's Admin Ops API expects it (header authentication, signed
//! payload hash).

use chrono::{DateTime, Utc};
use hos_core::crypto::{hmac_sha256, sha256_hex};

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
const SERVICE: &str = "s3";

/// Percent-encodes everything but RFC 3986 unreserved characters.
pub(crate) fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(b));
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The canonical (sorted, encoded) query string, which is also sent as is.
pub(crate) fn canonical_query(params: &[(&str, String)]) -> String {
    let mut pairs: Vec<(String, String)> =
        params.iter().map(|(k, v)| (encode(k), encode(v))).collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Headers of a signed request.
pub(crate) struct Signed {
    /// `x-amz-date`.
    pub date: String,
    /// `x-amz-content-sha256`.
    pub content_sha256: String,
    /// `Authorization`.
    pub authorization: String,
}

/// What is signed.
pub(crate) struct Request<'a> {
    pub method: &'a str,
    /// `Host` header value (with the port when it is not the default).
    pub host: &'a str,
    /// Absolute path, already encoded.
    pub path: &'a str,
    /// [`canonical_query`] output.
    pub query: &'a str,
    pub body: &'a [u8],
}

/// Signs `req` for `region` at `now`.
pub(crate) fn sign(
    req: &Request<'_>,
    access_key: &str,
    secret_key: &str,
    region: &str,
    now: DateTime<Utc>,
) -> Signed {
    let date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let day = &date[..8];
    let content_sha256 = sha256_hex(req.body);
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical = format!(
        "{}\n{}\n{}\nhost:{}\nx-amz-content-sha256:{}\nx-amz-date:{}\n\n{}\n{}",
        req.method,
        req.path,
        req.query,
        req.host,
        content_sha256,
        date,
        signed_headers,
        content_sha256
    );
    let scope = format!("{day}/{region}/{SERVICE}/aws4_request");
    let to_sign = format!(
        "{ALGORITHM}\n{date}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let mut key = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), day.as_bytes());
    for part in [region, SERVICE, "aws4_request"] {
        key = hmac_sha256(&key, part.as_bytes());
    }
    let signature = hex::encode(hmac_sha256(&key, to_sign.as_bytes()));
    Signed {
        authorization: format!(
            "{ALGORITHM} Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}"
        ),
        date,
        content_sha256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn query_is_sorted_and_encoded() {
        assert_eq!(
            canonical_query(&[
                ("uid", "hos-1".into()),
                ("display-name", "Ada Lovelace & co".into()),
                ("quota", String::new()),
            ]),
            "display-name=Ada%20Lovelace%20%26%20co&quota=&uid=hos-1"
        );
    }

    /// "GET Bucket Lifecycle" example of the AWS Signature Version 4
    /// documentation.
    #[test]
    fn signature_is_stable() {
        let now = Utc.with_ymd_and_hms(2013, 5, 24, 0, 0, 0).unwrap();
        let req = Request {
            method: "GET",
            host: "examplebucket.s3.amazonaws.com",
            path: "/",
            query: "lifecycle=",
            body: b"",
        };
        let s = sign(
            &req,
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "us-east-1",
            now,
        );
        assert_eq!(
            s.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;x-amz-content-sha256;x-amz-date, \
             Signature=fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543"
        );
    }
}
