//! Agreements in the client area (`/client/agreements`): the published
//! agreements, their text, the company's signature and the client's own.
//!
//! Signing stores who signed (name, title, the signed-in user), when, from
//! which address and browser, and the SHA-256 of the text that was shown.
//! It is an electronic acceptance record, not a qualified electronic
//! signature. Only the account owner signs: a signature binds the account.

use askama::Template;
use axum::Router;
use axum::extract::{Form, Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use hos_db::repo::agreements::{self as arepo, ClientAgreement, NewSignature, VersionRow};
use hos_db::repo::clients;
use serde::Deserialize;
use uuid::Uuid;

use super::{MemberAccess, audit_client, no_store, setup};
use crate::error::{AppError, AppResult};
use crate::extract::{ClientIp, CurrentClient, UserAgent};
use crate::flash::{self, SetFlash};
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::view::{Crumb, PageCtx, render};

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/client/agreements", get(list))
        .route("/client/agreements/{slug}", get(show))
        .route("/client/agreements/{slug}/sign", post(sign))
}

/// A row of the list.
pub struct ListItem {
    pub slug: String,
    pub title: String,
    pub summary: String,
    pub version: i32,
    /// `signed`, `pending`, `outdated` (an older version is signed) or
    /// `info` (no signature asked).
    pub state: &'static str,
    /// When the client signed the current version.
    pub signed_at: String,
}

fn item(ctx: &PageCtx, a: &ClientAgreement) -> ListItem {
    let state = match (&a.signature, a.agreement.requires_signature, a.signed_older) {
        (Some(_), _, _) => "signed",
        (None, false, _) => "info",
        (None, true, Some(_)) => "outdated",
        (None, true, None) => "pending",
    };
    ListItem {
        slug: a.agreement.slug.clone(),
        title: a.latest.title.clone(),
        summary: a.agreement.summary.clone().unwrap_or_default(),
        version: a.latest.version,
        state,
        signed_at: a
            .signature
            .as_ref()
            .map(|s| ctx.datetime(&s.signed_at))
            .unwrap_or_default(),
    }
}

#[derive(Template)]
#[template(path = "client/agreements.html")]
struct ListPage {
    ctx: PageCtx,
    items: Vec<ListItem>,
}
crate::page!(ListPage);

async fn list(
    State(state): State<AppState>,
    tenant: Tenant,
    client: CurrentClient,
    access: MemberAccess,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let mut conn = state.pool.acquire().await?;
    let rows = arepo::for_client(&mut conn, tenant.id, client.client_id).await?;
    drop(conn);
    let items = rows.iter().map(|a| item(&ctx, a)).collect();
    let title = ctx.t("agreements.title");
    setup(
        &mut ctx,
        &client,
        &access,
        title.clone(),
        vec![Crumb::current(title)],
    );
    render(&ListPage { ctx, items })
}

/// A signature block of the document view.
pub struct Party {
    pub name: String,
    pub title: String,
    pub company: String,
    pub at: String,
    pub ip: String,
}

/// The company's signature of a version, if any.
pub fn company_party(ctx: &PageCtx, v: &VersionRow, company: &str) -> Option<Party> {
    Some(Party {
        name: v.company_signer_name.clone()?,
        title: v.company_signer_title.clone().unwrap_or_default(),
        company: company.to_owned(),
        at: ctx.datetime(&v.company_signed_at?),
        ip: v
            .company_signer_ip
            .map(|i| i.to_string())
            .unwrap_or_default(),
    })
}

#[derive(Template)]
#[template(path = "client/agreement.html")]
struct ShowPage {
    ctx: PageCtx,
    slug: String,
    title: String,
    version: i32,
    version_id: String,
    published: String,
    sha256: String,
    body_html: String,
    company: Option<Party>,
    client: Option<Party>,
    requires_signature: bool,
    /// Pre-filled signer fields.
    signer: String,
    company_name: String,
}
crate::page!(ShowPage);

async fn load(
    state: &AppState,
    tenant: &Tenant,
    slug: &str,
) -> AppResult<(arepo::AgreementRow, VersionRow)> {
    let a = arepo::published_by_slug(&state.pool, tenant.id, slug)
        .await?
        .ok_or(AppError::NotFound)?;
    let v = arepo::latest_version(&state.pool, tenant.id, a.id)
        .await?
        .ok_or(AppError::NotFound)?;
    Ok((a, v))
}

async fn show(
    State(state): State<AppState>,
    tenant: Tenant,
    client: CurrentClient,
    access: MemberAccess,
    Path(slug): Path<String>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let (a, v) = load(&state, &tenant, &slug).await?;
    let sig = arepo::signature(&state.pool, tenant.id, v.id, client.client_id).await?;
    let row = clients::get_client(&state.pool, tenant.id, client.client_id)
        .await?
        .ok_or(AppError::NotFound)?;
    let legal_name = arepo::company_name(&state.pool, tenant.id).await?;
    let company = company_party(&ctx, &v, &legal_name);
    let signed = sig.map(|s| Party {
        name: s.signer_name,
        title: s.signer_title.unwrap_or_default(),
        company: s.signer_company.unwrap_or_default(),
        at: ctx.datetime(&s.signed_at),
        ip: s.ip.map(|i| i.to_string()).unwrap_or_default(),
    });
    let crumbs = vec![
        Crumb::link(ctx.t("agreements.title"), ctx.url("/client/agreements")),
        Crumb::current(v.title.clone()),
    ];
    setup(&mut ctx, &client, &access, v.title.clone(), crumbs);
    let res = render(&ShowPage {
        slug: a.slug,
        title: v.title.clone(),
        version: v.version,
        version_id: v.id.to_string(),
        published: ctx.datetime(&v.published_at),
        sha256: v.body_sha256.clone(),
        body_html: crate::markdown::render_without_images(&v.body),
        company,
        client: signed,
        requires_signature: a.requires_signature,
        signer: format!("{} {}", client.user.first_name, client.user.last_name)
            .trim()
            .to_owned(),
        company_name: row.company_name.unwrap_or_default(),
        ctx,
    })?;
    Ok(no_store(res))
}

#[derive(Debug, Deserialize)]
struct SignForm {
    #[serde(default)]
    version: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    company: String,
    #[serde(default)]
    accept: String,
}

fn line(s: &str, max: usize) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max)
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn sign(
    State(state): State<AppState>,
    tenant: Tenant,
    client: CurrentClient,
    ip: ClientIp,
    ua: UserAgent,
    Path(slug): Path<String>,
    ctx: PageCtx,
    Form(f): Form<SignForm>,
) -> AppResult<Response> {
    let (a, v) = load(&state, &tenant, &slug).await?;
    let back = ctx.url(format!("/client/agreements/{}", a.slug));
    let fail = |key: &str| Ok(flash::redirect(&back, SetFlash::error(ctx.t(key))));
    if !a.requires_signature {
        return Err(AppError::NotFound);
    }
    // The text may have been republished while the page was open.
    if f.version.parse::<Uuid>().ok() != Some(v.id) {
        return fail("agreements.changed");
    }
    let name = line(&f.name, 200);
    if name.chars().count() < 2 {
        return fail("agreements.name_required");
    }
    if f.accept != "1" {
        return fail("agreements.accept_required");
    }
    let title = line(&f.title, 200);
    let company = line(&f.company, 200);
    let agent: Option<String> = ua.0.as_deref().map(|u| u.chars().take(400).collect());
    let stored = arepo::sign(
        &state.pool,
        tenant.id,
        &NewSignature {
            version_id: v.id,
            client_id: client.client_id,
            user_id: Some(client.user_id),
            name: &name,
            title: Some(title.as_str()).filter(|s| !s.is_empty()),
            company: Some(company.as_str()).filter(|s| !s.is_empty()),
            email: Some(client.user.email.as_str()),
            ip: Some(ip.0),
            user_agent: agent.as_deref(),
            body_sha256: &v.body_sha256,
        },
    )
    .await?;
    if stored.is_none() {
        return fail("agreements.already_signed");
    }
    audit_client(
        &state,
        &tenant,
        &client,
        ip,
        &ua,
        "client.agreement.signed",
        Some(("agreement_version", v.id)),
    )
    .await;
    Ok(flash::redirect(
        &back,
        SetFlash::success(ctx.t("agreements.signed_ok")),
    ))
}
