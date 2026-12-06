//! Agreements: staff write, publish and sign for the company; the client
//! reads and signs in the client area; the record keeps the hash, and a
//! new version asks for a new signature.

use axum::http::StatusCode;
use hos_db::repo::agreements as arepo;

use crate::biz_support::{login, owner, staff};
use crate::common::TestApp;

#[tokio::test]
async fn agreement_is_published_signed_by_both_sides_and_versioned() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let (_, client_id, client_email) = owner(&app, "sozlesme").await;

    // Staff: create, write, publish, sign for the company.
    let csrf = staff(&mut app, "admin").await;
    let created = app
        .post(
            "/admin/agreements",
            &[
                ("csrf_token", &csrf),
                ("title", "Veri İşleme Sözleşmesi"),
                ("slug", ""),
                ("requires_signature", "1"),
            ],
        )
        .await;
    assert_eq!(created.status, StatusCode::SEE_OTHER, "{}", created.body);
    let a = arepo::list(app.pool(), app.tenant_id)
        .await
        .unwrap()
        .remove(0)
        .agreement;
    assert_eq!(a.slug, "veri-isleme-sozlesmesi");
    assert_eq!(a.status, "draft");
    let admin_path = format!("/admin/agreements/{}", a.id);
    let saved = app
        .post(
            &admin_path,
            &[
                ("csrf_token", &csrf),
                ("title", "Veri İşleme Sözleşmesi"),
                ("summary", "KVKK m.12"),
                ("body", "## 1. Konu\n\nBirinci sürüm metni."),
                ("requires_signature", "1"),
                ("sort_order", "0"),
            ],
        )
        .await;
    assert_eq!(saved.status, StatusCode::SEE_OTHER, "{}", saved.body);
    let published = app
        .post(&format!("{admin_path}/publish"), &[("csrf_token", &csrf)])
        .await;
    assert_eq!(published.status, StatusCode::SEE_OTHER);
    let v1 = arepo::latest_version(app.pool(), app.tenant_id, a.id)
        .await
        .unwrap()
        .expect("version 1");
    assert_eq!(v1.version, 1);
    // Publishing the same text again makes no new version.
    app.post(&format!("{admin_path}/publish"), &[("csrf_token", &csrf)])
        .await;
    assert_eq!(
        arepo::versions(app.pool(), app.tenant_id, a.id)
            .await
            .unwrap()
            .len(),
        1
    );
    let v1_id = v1.id.to_string();
    let signed = app
        .post(
            &format!("{admin_path}/sign"),
            &[
                ("csrf_token", &csrf),
                ("version", &v1_id),
                ("name", "Ferit Yetkili"),
                ("title", "Şirket Müdürü"),
                ("accept", "1"),
            ],
        )
        .await;
    assert_eq!(signed.status, StatusCode::SEE_OTHER, "{}", signed.body);
    let edit = app.get(&admin_path).await;
    assert_eq!(edit.status, StatusCode::OK, "{}", edit.body);
    assert!(edit.body.contains("Ferit Yetkili"));

    // Client: sees it pending, reads it with the company's signature, signs.
    login(&mut app, &client_email).await;
    assert_eq!(
        arepo::pending_count(app.pool(), app.tenant_id, client_id)
            .await
            .unwrap(),
        1
    );
    let list = app.get("/client/agreements").await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert!(list.body.contains("Veri İşleme Sözleşmesi"));
    let path = "/client/agreements/veri-isleme-sozlesmesi";
    let page = app.get(path).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("Birinci sürüm metni."));
    assert!(page.body.contains("Ferit Yetkili"));
    assert!(page.body.contains(&v1.body_sha256));
    let token = page.csrf();
    // Without the acceptance box nothing is stored.
    let refused = app
        .post(
            &format!("{path}/sign"),
            &[
                ("csrf_token", &token),
                ("version", &v1_id),
                ("name", "Deneme Müşteri"),
            ],
        )
        .await;
    assert_eq!(refused.status, StatusCode::SEE_OTHER);
    assert!(
        arepo::signature(app.pool(), app.tenant_id, v1.id, client_id)
            .await
            .unwrap()
            .is_none()
    );
    let ok = app
        .post(
            &format!("{path}/sign"),
            &[
                ("csrf_token", &token),
                ("version", &v1_id),
                ("name", "Deneme  Müşteri"),
                ("title", "Yetkili"),
                ("company", "Örnek A.Ş."),
                ("accept", "1"),
            ],
        )
        .await;
    assert_eq!(ok.status, StatusCode::SEE_OTHER, "{}", ok.body);
    let sig = arepo::signature(app.pool(), app.tenant_id, v1.id, client_id)
        .await
        .unwrap()
        .expect("signature");
    assert_eq!(sig.signer_name, "Deneme Müşteri");
    assert_eq!(sig.body_sha256, v1.body_sha256);
    assert_eq!(sig.signer_email.as_deref(), Some(client_email.as_str()));
    assert!(sig.ip.is_some());
    let page = app.get(path).await;
    assert!(page.body.contains("Örnek A.Ş."));
    assert!(!page.body.contains("/sign\""), "no second signature form");
    assert_eq!(
        arepo::pending_count(app.pool(), app.tenant_id, client_id)
            .await
            .unwrap(),
        0
    );

    // Staff: the record is intact; a new text is a new version to sign.
    let csrf = staff(&mut app, "admin").await;
    let record = app
        .get(&format!("/admin/agreements/signatures/{}", sig.id))
        .await;
    assert_eq!(record.status, StatusCode::OK, "{}", record.body);
    assert!(record.body.contains("Deneme Müşteri"));
    assert!(record.body.contains("alert--success") || record.body.contains("success"));
    app.post(
        &admin_path,
        &[
            ("csrf_token", &csrf),
            ("title", "Veri İşleme Sözleşmesi"),
            ("body", "## 1. Konu\n\nİkinci sürüm metni."),
            ("requires_signature", "1"),
        ],
    )
    .await;
    app.post(&format!("{admin_path}/publish"), &[("csrf_token", &csrf)])
        .await;
    let v2 = arepo::latest_version(app.pool(), app.tenant_id, a.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(v2.version, 2);
    assert!(v2.company_signed_at.is_none());
    assert_eq!(
        arepo::pending_count(app.pool(), app.tenant_id, client_id)
            .await
            .unwrap(),
        1,
        "the new version awaits the client again"
    );
    // The stored first version and its signature are untouched.
    let kept = arepo::version(app.pool(), app.tenant_id, v1.id)
        .await
        .unwrap()
        .unwrap();
    assert!(kept.body.contains("Birinci sürüm metni."));
    // A published agreement cannot be deleted.
    let del = app
        .post(&format!("{admin_path}/delete"), &[("csrf_token", &csrf)])
        .await;
    assert_eq!(del.status, StatusCode::SEE_OTHER);
    assert!(
        arepo::get(app.pool(), app.tenant_id, a.id)
            .await
            .unwrap()
            .is_some()
    );
    app.cleanup().await;
}
