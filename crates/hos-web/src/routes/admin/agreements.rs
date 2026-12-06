//! `/admin/agreements` — agreements clients sign in the client area: the
//! draft text (Markdown), publishing (an immutable, hashed version), the
//! company's own signature on a version and the list of client signatures
//! with a printable record of each. Needs `settings.manage`.
//!
//! A published version and a signature are never edited: changing the text
//! means publishing a new version, which clients are asked to sign again.

use askama::Template;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use hos_core::crypto::sha256_hex;
use hos_db::repo::agreements::{
    self as arepo, AgreementInput, AgreementListRow, AgreementRow, SignatureListRow, VersionRow,
};
use serde_json::json;
use uuid::Uuid;

use super::common::{self, Audit, FormData, done, failed};
use crate::error::{AppError, AppResult};
use crate::extract::{RequirePermission, perm};
use crate::routes::client::agreements::{Party, company_party};
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::view::{PageCtx, render};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/agreements", get(list).post(create))
        .route("/admin/agreements/{id}", get(edit).post(update))
        .route("/admin/agreements/{id}/publish", post(publish))
        .route("/admin/agreements/{id}/sign", post(sign))
        .route("/admin/agreements/{id}/status", post(status))
        .route("/admin/agreements/{id}/delete", post(delete))
        .route("/admin/agreements/signatures/{id}", get(record))
}

const BACK: &str = "/admin/agreements";
const MAX_BODY: usize = 200_000;

#[derive(Template)]
#[template(path = "admin/agreements/list.html")]
struct ListPage {
    ctx: PageCtx,
    rows: Vec<AgreementListRow>,
}
crate::page!(ListPage);

async fn list(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let rows = arepo::list(&state.pool, tenant.id).await?;
    let title = ctx.t("agreements.admin.title");
    common::page(&mut ctx, &staff, &title, &[]);
    render(&ListPage { ctx, rows })
}

/// Reads the form; `Err` is the message key of the first problem.
fn input(f: &FormData, slug: Option<&str>) -> Result<AgreementInput, &'static str> {
    let title = f.text("title", 200);
    if title.is_empty() {
        return Err("agreements.admin.title_required");
    }
    let slug = match slug {
        Some(s) => s.to_owned(),
        None => {
            let raw = f.text("slug", 100);
            let s = crate::markdown::slugify(if raw.is_empty() { &title } else { &raw });
            if s.is_empty() {
                return Err("agreements.admin.slug_invalid");
            }
            s.chars()
                .take(100)
                .collect::<String>()
                .trim_matches('-')
                .to_owned()
        }
    };
    let body = f.body("body", MAX_BODY);
    Ok(AgreementInput {
        slug,
        title,
        summary: f.opt("summary", 400),
        body,
        requires_signature: f.flag("requires_signature"),
        sort_order: f
            .int("sort_order")
            .ok()
            .flatten()
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0),
    })
}

async fn create(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
    f: FormData,
) -> AppResult<Response> {
    let a = match input(&f, None) {
        Ok(a) => a,
        Err(key) => return Ok(failed(&ctx, BACK, ctx.t(key))),
    };
    let Some(row) = arepo::create(&state.pool, tenant.id, &a).await? else {
        return Ok(failed(&ctx, BACK, ctx.t("agreements.admin.slug_taken")));
    };
    au.log(
        &state,
        "agreement.create",
        Some(("agreement", row.id)),
        json!({"slug": row.slug, "title": row.title}),
    )
    .await?;
    Ok(done(
        &ctx,
        &format!("{BACK}/{}", row.id),
        "admin.common.saved",
    ))
}

async fn load(state: &AppState, tenant: &Tenant, id: Uuid) -> AppResult<AgreementRow> {
    arepo::get(&state.pool, tenant.id, id)
        .await?
        .ok_or(AppError::NotFound)
}

#[derive(Template)]
#[template(path = "admin/agreements/edit.html")]
struct EditPage {
    ctx: PageCtx,
    a: AgreementRow,
    versions: Vec<VersionRow>,
    latest: Option<VersionRow>,
    /// The draft differs from the newest published version.
    changed: bool,
    signatures: Vec<SignatureListRow>,
    /// Default signer name (the signed-in staff member).
    staff_name: String,
}
crate::page!(EditPage);

impl EditPage {
    fn when(&self, dt: &chrono::DateTime<chrono::Utc>) -> String {
        self.ctx.datetime(dt)
    }
    fn company_signed(&self, v: &VersionRow) -> String {
        match (&v.company_signer_name, &v.company_signed_at) {
            (Some(n), Some(at)) => format!("{n} · {}", self.ctx.datetime(at)),
            _ => String::new(),
        }
    }
    fn latest_unsigned(&self) -> bool {
        self.latest
            .as_ref()
            .is_some_and(|v| v.company_signed_at.is_none())
    }
    fn ip(&self, s: &SignatureListRow) -> String {
        s.signature.ip.map(|i| i.to_string()).unwrap_or_default()
    }
}

async fn edit(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    Path(id): Path<Uuid>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let a = load(&state, &tenant, id).await?;
    let versions = arepo::versions(&state.pool, tenant.id, a.id).await?;
    let latest = versions.first().cloned();
    let signatures = arepo::signatures(&state.pool, tenant.id, a.id, 500).await?;
    let changed = latest
        .as_ref()
        .is_none_or(|v| v.body_sha256 != sha256_hex(a.body.as_bytes()) || v.title != a.title);
    let title = a.title.clone();
    common::page(
        &mut ctx,
        &staff,
        &title,
        &[("agreements.admin.title", BACK)],
    );
    render(&EditPage {
        staff_name: format!("{} {}", staff.user.first_name, staff.user.last_name)
            .trim()
            .to_owned(),
        ctx,
        a,
        versions,
        latest,
        changed,
        signatures,
    })
}

async fn update(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
    f: FormData,
) -> AppResult<Response> {
    let a = load(&state, &tenant, id).await?;
    let back = format!("{BACK}/{}", a.id);
    let new = match input(&f, Some(&a.slug)) {
        Ok(n) => n,
        Err(key) => return Ok(failed(&ctx, &back, ctx.t(key))),
    };
    arepo::update(&state.pool, tenant.id, a.id, &new).await?;
    au.log(
        &state,
        "agreement.update",
        Some(("agreement", a.id)),
        json!({"title": new.title, "requires_signature": new.requires_signature}),
    )
    .await?;
    Ok(done(&ctx, &back, "agreements.admin.draft_saved"))
}

async fn publish(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
) -> AppResult<Response> {
    let a = load(&state, &tenant, id).await?;
    let back = format!("{BACK}/{}", a.id);
    if a.body.trim().is_empty() {
        return Ok(failed(&ctx, &back, ctx.t("agreements.admin.body_required")));
    }
    let hash = sha256_hex(a.body.as_bytes());
    if let Some(v) = arepo::latest_version(&state.pool, tenant.id, a.id).await?
        && v.body_sha256 == hash
        && v.title == a.title
    {
        // Same text: only make it visible again.
        arepo::set_status(&state.pool, tenant.id, a.id, "published").await?;
        return Ok(done(&ctx, &back, "agreements.admin.published"));
    }
    let mut conn = state.pool.acquire().await?;
    let v = arepo::publish(&mut conn, tenant.id, a.id, &hash, Some(staff.user_id))
        .await?
        .ok_or(AppError::NotFound)?;
    drop(conn);
    au.log(
        &state,
        "agreement.publish",
        Some(("agreement", a.id)),
        json!({"version": v.version, "sha256": v.body_sha256}),
    )
    .await?;
    Ok(done(&ctx, &back, "agreements.admin.published"))
}

/// Signs the newest version for the company.
async fn sign(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
    f: FormData,
) -> AppResult<Response> {
    let a = load(&state, &tenant, id).await?;
    let back = format!("{BACK}/{}", a.id);
    let Some(v) = arepo::latest_version(&state.pool, tenant.id, a.id).await? else {
        return Ok(failed(&ctx, &back, ctx.t("agreements.admin.not_published")));
    };
    if f.id::<Uuid>("version") != Some(v.id) {
        return Ok(failed(&ctx, &back, ctx.t("agreements.changed")));
    }
    let name = f.text("name", 200);
    if name.chars().count() < 2 || !f.flag("accept") {
        return Ok(failed(&ctx, &back, ctx.t("agreements.name_required")));
    }
    let title = f.opt("title", 200);
    if !arepo::sign_for_company(
        &state.pool,
        tenant.id,
        v.id,
        staff.user_id,
        &name,
        title.as_deref(),
        Some(au.ip()),
    )
    .await?
    {
        return Ok(failed(&ctx, &back, ctx.t("agreements.already_signed")));
    }
    au.log(
        &state,
        "agreement.company_sign",
        Some(("agreement", a.id)),
        json!({"version": v.version, "name": name, "title": title}),
    )
    .await?;
    Ok(done(&ctx, &back, "agreements.signed_ok"))
}

/// Archives (hides from clients) or restores an agreement.
async fn status(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
    f: FormData,
) -> AppResult<Response> {
    let a = load(&state, &tenant, id).await?;
    let back = format!("{BACK}/{}", a.id);
    let has_version = arepo::latest_version(&state.pool, tenant.id, a.id)
        .await?
        .is_some();
    let to = match (f.text("status", 20).as_str(), has_version) {
        ("archived", _) => "archived",
        ("published", true) => "published",
        _ => return Ok(failed(&ctx, &back, ctx.t("agreements.admin.not_published"))),
    };
    arepo::set_status(&state.pool, tenant.id, a.id, to).await?;
    au.log(
        &state,
        "agreement.status",
        Some(("agreement", a.id)),
        json!({"from": a.status, "to": to}),
    )
    .await?;
    Ok(done(&ctx, &back, "admin.common.saved"))
}

async fn delete(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
) -> AppResult<Response> {
    let a = load(&state, &tenant, id).await?;
    if !arepo::delete_unpublished(&state.pool, tenant.id, a.id).await? {
        return Ok(failed(
            &ctx,
            &format!("{BACK}/{}", a.id),
            ctx.t("agreements.admin.delete_published"),
        ));
    }
    au.log(
        &state,
        "agreement.delete",
        Some(("agreement", a.id)),
        json!({"slug": a.slug}),
    )
    .await?;
    Ok(done(&ctx, BACK, "admin.common.deleted"))
}

#[derive(Template)]
#[template(path = "admin/agreements/record.html")]
struct RecordPage {
    ctx: PageCtx,
    agreement_id: Uuid,
    title: String,
    version: i32,
    published: String,
    sha256: String,
    /// The signature was given for exactly this text.
    intact: bool,
    body_html: String,
    company: Option<Party>,
    client: Option<Party>,
    client_id: String,
    email: String,
    user_agent: String,
}
crate::page!(RecordPage);

/// Printable record of one client signature.
async fn record(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    Path(id): Path<Uuid>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let s = arepo::signature_by_id(&state.pool, tenant.id, id)
        .await?
        .ok_or(AppError::NotFound)?;
    let v = arepo::version(&state.pool, tenant.id, s.version_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let legal_name = arepo::company_name(&state.pool, tenant.id).await?;
    let title = v.title.clone();
    let agreement_href = format!("{BACK}/{}", v.agreement_id);
    common::page(
        &mut ctx,
        &staff,
        &title,
        &[
            ("agreements.admin.title", BACK),
            ("agreements.admin.record", agreement_href.as_str()),
        ],
    );
    render(&RecordPage {
        agreement_id: v.agreement_id,
        title,
        version: v.version,
        published: ctx.datetime(&v.published_at),
        intact: s.body_sha256 == v.body_sha256 && sha256_hex(v.body.as_bytes()) == v.body_sha256,
        sha256: v.body_sha256.clone(),
        body_html: crate::markdown::render_without_images(&v.body),
        company: company_party(&ctx, &v, &legal_name),
        client: Some(Party {
            name: s.signer_name,
            title: s.signer_title.unwrap_or_default(),
            company: s.signer_company.unwrap_or_default(),
            at: ctx.datetime(&s.signed_at),
            ip: s.ip.map(|i| i.to_string()).unwrap_or_default(),
        }),
        client_id: s.client_id.to_string(),
        email: s.signer_email.unwrap_or_default(),
        user_agent: s.user_agent.unwrap_or_default(),
        ctx,
    })
}
