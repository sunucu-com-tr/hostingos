//! E-mail to many clients: who may send, who gets a notice and a campaign,
//! one message per address, a draft that goes out once, and the unsubscribe
//! link of a campaign.

use crate::biz_support::{active_service_of, owner, owner_with_email, post, product, staff};
use crate::common::TestApp;
use hos_core::ids::ClientId;
use hos_db::repo::mailings as repo;
use http::StatusCode;

async fn opt_in(app: &TestApp, client: ClientId) {
    sqlx::query("update clients set marketing_opt_in = true where id = $1")
        .bind(client)
        .execute(app.pool())
        .await
        .unwrap();
}

/// Addresses a mailing was queued for.
async fn queued(app: &TestApp, id: repo::MailingId) -> Vec<String> {
    let mut v: Vec<String> = sqlx::query_scalar(
        "select to_address::text from email_log where related_type = 'mailing' and related_id = $1",
    )
    .bind(id)
    .fetch_all(app.pool())
    .await
    .unwrap();
    v.sort();
    v
}

async fn draft(app: &mut TestApp, csrf: &str, fields: &[(&str, &str)]) -> repo::MailingId {
    let mut all = vec![("subject", "Planlı çalışma"), ("body", "Merhaba **dünya**")];
    all.extend_from_slice(fields);
    let r = post(app, "/admin/mailings", csrf, &all).await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let id = r.location().rsplit('/').next().unwrap().to_owned();
    uuid::Uuid::parse_str(&id).expect("draft id").into()
}

#[tokio::test]
async fn a_mailing_reaches_the_chosen_clients_once() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let vps = product(&app).await;
    let (_, a, a_mail) = owner(&app, "birinci").await;
    let (_, b, b_mail) = owner(&app, "ikinci").await;
    // A second account with the address of the first one.
    sqlx::query("update clients set email = $2 where id = $1")
        .bind(owner_with_email(&app, "ayni", "ayni@client.test").await.1)
        .bind(a_mail.to_uppercase())
        .execute(app.pool())
        .await
        .unwrap();
    let (_, closed, _) = owner(&app, "kapali").await;
    sqlx::query("update clients set status = 'closed' where id = $1")
        .bind(closed)
        .execute(app.pool())
        .await
        .unwrap();
    active_service_of(&app, b, vps).await;

    // Support staff cannot write to everybody.
    let csrf = staff(&mut app, "support").await;
    assert_eq!(
        app.get("/admin/mailings").await.status,
        StatusCode::FORBIDDEN
    );
    let r = post(&mut app, "/admin/mailings", &csrf, &[("subject", "x")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);

    let csrf = staff(&mut app, "admin").await;
    let id = draft(&mut app, &csrf, &[("kind", "notice"), ("audience", "all")]).await;
    let page = app.get(&format!("/admin/mailings/{id}")).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    assert!(page.body.contains("<strong>dünya</strong>"));
    assert!(queued(&app, id).await.is_empty(), "a draft goes to nobody");
    let row = repo::get(app.pool(), app.tenant_id, id)
        .await
        .unwrap()
        .unwrap();
    let to = repo::recipients(app.pool(), app.tenant_id, &row)
        .await
        .unwrap();
    let hits = |m: &str| {
        to.iter()
            .filter(|r| r.email.eq_ignore_ascii_case(m))
            .count()
    };
    assert_eq!((hits(&a_mail), hits(&b_mail)), (1, 1));
    assert!(to.iter().all(|r| r.client_id != closed));

    // A number that is no longer right sends nothing and keeps the draft.
    let send = format!("/admin/mailings/{id}/send");
    post(&mut app, &send, &csrf, &[("expected", "9999")]).await;
    assert!(queued(&app, id).await.is_empty());
    let n = to.len().to_string();
    post(&mut app, &send, &csrf, &[("expected", &n)]).await;
    assert_eq!(queued(&app, id).await.len(), to.len());
    // Sent once; no longer editable or deletable.
    post(&mut app, &send, &csrf, &[("expected", &n)]).await;
    post(
        &mut app,
        &format!("/admin/mailings/{id}/delete"),
        &csrf,
        &[],
    )
    .await;
    assert_eq!(queued(&app, id).await.len(), to.len());
    let page = app.get(&format!("/admin/mailings/{id}")).await;
    assert_eq!(page.status, StatusCode::OK);
    assert!(!page.body.contains(&send));

    // By product: only the client with a live service of it.
    let p = vps.to_string();
    let before = repo::list(app.pool(), app.tenant_id, 50)
        .await
        .unwrap()
        .len();
    post(
        &mut app,
        "/admin/mailings",
        &csrf,
        &[
            ("subject", "x"),
            ("body", "y"),
            ("kind", "notice"),
            ("audience", "all"),
            ("product_ids", &p),
        ],
    )
    .await;
    let after = repo::list(app.pool(), app.tenant_id, 50)
        .await
        .unwrap()
        .len();
    assert_eq!(before, after, "ticked products with another audience");
    let id = draft(
        &mut app,
        &csrf,
        &[
            ("kind", "notice"),
            ("audience", "products"),
            ("product_ids", &p),
        ],
    )
    .await;
    post(
        &mut app,
        &format!("/admin/mailings/{id}/send"),
        &csrf,
        &[("expected", "1")],
    )
    .await;
    assert_eq!(queued(&app, id).await, [b_mail.as_str()]);

    // A campaign: only who opted in, with a working unsubscribe link.
    opt_in(&app, a).await;
    let campaign = [("kind", "campaign"), ("audience", "all")];
    let id = draft(&mut app, &csrf, &campaign).await;
    post(
        &mut app,
        &format!("/admin/mailings/{id}/send"),
        &csrf,
        &[("expected", "1")],
    )
    .await;
    assert_eq!(queued(&app, id).await, [a_mail.as_str()]);
    let token = repo::campaign_token(app.pool(), app.tenant_id, id, a)
        .await
        .unwrap()
        .expect("campaign token");
    let link = format!("/unsubscribe/{token}");
    let text: String = sqlx::query_scalar("select body_text from email_log where related_id = $1")
        .bind(id)
        .fetch_one(app.pool())
        .await
        .unwrap();
    assert!(text.contains(&link), "{text}");

    // Opening the link changes nothing; the provider's cookieless POST does.
    let still = |app: &TestApp| {
        let pool = app.pool().clone();
        async move {
            sqlx::query_scalar::<_, bool>("select marketing_opt_in from clients where id = $1")
                .bind(a)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    app.cookies.clear();
    assert_eq!(app.get(&link).await.status, StatusCode::OK);
    assert!(still(&app).await);
    app.cookies.clear();
    let r = app.post(&link, &[("List-Unsubscribe", "One-Click")]).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(!still(&app).await);
    let unknown = format!("/unsubscribe/{}", uuid::Uuid::now_v7());
    assert_eq!(app.get(&unknown).await.status, StatusCode::NOT_FOUND);
    assert_eq!(app.post(&unknown, &[]).await.status, StatusCode::NOT_FOUND);
    app.cleanup().await;
}
