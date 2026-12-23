//! Database backup to Google Drive (`hos_billing::backup`) against a mock
//! of Google's endpoints: the consent round trip, the upload of a dump and
//! the pruning of old ones.

use hos_billing::backup::{DriveClient, FOLDER_KEY, TOKEN_KEY};
use hos_core::CoreError;
use hos_db::repo::platform;
use serde_json::json;
use wiremock::matchers::{body_string_contains, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::Env;

const REDIRECT: &str = "https://panel.test/admin/settings/backup/callback";

fn state_of(consent: &str) -> String {
    url::Url::parse(consent)
        .unwrap()
        .query_pairs()
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
        .unwrap()
}

#[tokio::test]
async fn consent_upload_and_pruning() {
    let Some(env) = Env::new().await else { return };
    let t = env.tenant;
    let server = MockServer::start().await;
    let base = server.uri();
    let client = DriveClient::with_endpoints(
        format!("{base}/auth"),
        format!("{base}/token"),
        format!("{base}/api"),
        format!("{base}/upload"),
    )
    .unwrap();

    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=authorization_code"))
        .and(body_string_contains("client_secret=s3cret"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"access_token": "at-0", "refresh_token": "rt-1"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=rt-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token": "at-1"})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/about"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"user": {"emailAddress": "owner@example.com"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "folder-1"})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/files/folder-1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"id": "folder-1", "trashed": false})),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload/files"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Location", format!("{base}/session/9").as_str()),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/session/9"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"id": "new", "name": "hostingos-2026-12-23-0330.dump", "size": "5"}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/files"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"files": [
            {"id": "new", "name": "hostingos-2026-12-23-0330.dump", "size": "5"},
            {"id": "mine", "name": "something-else.txt", "size": "1"},
            {"id": "d2", "name": "hostingos-2026-12-22-0330.dump", "size": "5"},
            {"id": "d1", "name": "hostingos-2026-12-21-0330.dump", "size": "5"},
        ]})))
        .mount(&server)
        .await;
    // Only the dump beyond `keep` goes; the foreign file stays.
    Mock::given(method("DELETE"))
        .and(path("/api/files/d1"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path_regex("^/api/files/(new|mine|d2)$"))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;

    // A manual run needs a connection.
    let err = env
        .billing
        .backup_request(t)
        .await
        .expect_err("not connected");
    assert!(matches!(err, CoreError::Validation(_)), "{err}");

    let consent = env
        .billing
        .backup_begin_connect(t, "id.apps.googleusercontent.com", "s3cret", REDIRECT)
        .await
        .unwrap();
    let state = state_of(&consent);

    // The state is single use: a wrong one burns the attempt.
    let err = env
        .billing
        .backup_finish_connect(t, &client, "other", "code", REDIRECT)
        .await
        .expect_err("forged state");
    assert!(matches!(err, CoreError::Validation(_)), "{err}");
    let err = env
        .billing
        .backup_finish_connect(t, &client, &state, "code", REDIRECT)
        .await
        .expect_err("attempt used up");
    assert!(matches!(err, CoreError::Validation(_)), "{err}");

    // Empty secret: the stored one is used again.
    let consent = env
        .billing
        .backup_begin_connect(t, "id.apps.googleusercontent.com", "", REDIRECT)
        .await
        .unwrap();
    let status = env
        .billing
        .backup_finish_connect(t, &client, &state_of(&consent), "code", REDIRECT)
        .await
        .unwrap();
    assert!(status.connected() && status.enabled);
    assert_eq!(status.account, "owner@example.com");
    assert_eq!(status.folder, "folder-1");
    let sealed = platform::get_setting(&env.pool, t, TOKEN_KEY)
        .await
        .unwrap()
        .unwrap();
    assert!(!sealed.as_str().unwrap().contains("rt-1"));

    env.billing.backup_set_schedule(t, true, 2).await.unwrap();
    let status = env.billing.backup_status(t).await.unwrap();
    let dump = std::env::temp_dir().join(format!("hos-it-{}.dump", uuid::Uuid::now_v7()));
    std::fs::write(&dump, b"PGDMP").unwrap();
    let uploaded = env
        .billing
        .backup_upload(t, &client, &status, &dump, "hostingos-2026-12-23-0330.dump")
        .await;
    std::fs::remove_file(&dump).unwrap();
    let uploaded = uploaded.unwrap();
    assert_eq!((uploaded.id.as_str(), uploaded.size), ("new", 5));
    assert_eq!(env.billing.backup_files(t, &client).await.unwrap().len(), 4);

    // Disconnecting forgets the token and the folder, not the client.
    env.billing.backup_disconnect(t).await.unwrap();
    let status = env.billing.backup_status(t).await.unwrap();
    assert!(!status.connected() && !status.enabled && status.has_secret);
    assert!(
        platform::get_setting(&env.pool, t, FOLDER_KEY)
            .await
            .unwrap()
            .is_none()
    );
    // Without a connection the task does nothing.
    let out = env.billing.database_backup(t).await.unwrap();
    assert_eq!(out["ran"], json!(false));
    env.cleanup().await;
}
