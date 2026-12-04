//! Search Console client against a mock of Google's endpoints.
//!
//! `fixtures/throwaway-test-key.pem` is an RSA key generated for this test
//! only; it belongs to no account.

use chrono::NaiveDate;
use hos_seo::search_console::{SearchConsoleClient, ServiceAccount};
use serde_json::json;
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn account() -> ServiceAccount {
    let key = json!({
        "type": "service_account",
        "client_email": "reader@example-project.iam.gserviceaccount.com",
        "private_key": include_str!("fixtures/throwaway-test-key.pem"),
        // Ignored on purpose: the client only ever talks to its own endpoint.
        "token_uri": "https://attacker.example/token",
    });
    ServiceAccount::parse(&key.to_string()).expect("key file")
}

#[tokio::test]
async fn token_sites_and_rows() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Ajwt-bearer",
        ))
        .and(body_string_contains("assertion=ey"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"access_token": "tok-1", "expires_in": 3599})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/sites"))
        .and(header("authorization", "Bearer tok-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "siteEntry": [{"siteUrl": "sc-domain:example.com", "permissionLevel": "siteRestrictedUser"}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/sites/sc-domain%3Aexample.com/searchAnalytics/query"))
        .and(body_string_contains("\"startDate\":\"2026-11-30\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rows": [
                {"keys": ["vps kiralama", "https://example.com/vps"], "clicks": 12.0, "impressions": 340.0, "ctr": 0.035, "position": 6.4},
                {"keys": ["ucuz hosting", "https://example.com/web-hosting"], "clicks": 3.0, "impressions": 90.0, "ctr": 0.033, "position": 11.2}
            ]
        })))
        .mount(&server)
        .await;

    let client = SearchConsoleClient::with_endpoints(
        format!("{}/token", server.uri()),
        format!("{}/api", server.uri()),
    )
    .unwrap();
    let token = client.access_token(&account()).await.expect("token");
    assert_eq!(token, "tok-1");
    let sites = client.sites(&token).await.expect("sites");
    assert_eq!(sites.len(), 1);
    assert_eq!(sites[0].url, "sc-domain:example.com");
    let day = NaiveDate::from_ymd_opt(2026, 11, 30).unwrap();
    let rows = client
        .day(&token, "sc-domain:example.com", day, 25_000)
        .await
        .expect("rows");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].query, "vps kiralama");
    assert_eq!(rows[0].page, "https://example.com/vps");
    assert_eq!((rows[0].clicks, rows[0].impressions), (12, 340));
}

#[tokio::test]
async fn a_rejected_key_names_googles_reason() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(400).set_body_json(
            json!({"error": "invalid_grant", "error_description": "Invalid JWT Signature."}),
        ))
        .mount(&server)
        .await;
    let client =
        SearchConsoleClient::with_endpoints(format!("{}/token", server.uri()), server.uri())
            .unwrap();
    let err = client.access_token(&account()).await.unwrap_err();
    assert!(err.to_string().contains("Invalid JWT Signature"), "{err}");
}
