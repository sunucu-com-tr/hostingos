//! `/unsubscribe/{token}`: turns marketing e-mail off for the address behind
//! the link of a campaign. `GET` only asks (mail scanners open links); the
//! button and the mail provider's one-click `POST` do it.

use askama::Template;
use axum::extract::{Path, State};
use axum::response::Response;
use hos_db::repo::mailings;
use uuid::Uuid;

use crate::error::{AppError, AppResult};
use crate::seo::{self, SeoPage};
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::view::{PageCtx, render};

#[derive(Template)]
#[template(path = "storefront/unsubscribe.html")]
struct UnsubscribePage {
    ctx: PageCtx,
    title: String,
    token: Uuid,
    done: bool,
}
crate::page!(UnsubscribePage);

async fn page(mut ctx: PageCtx, token: Uuid, done: bool) -> AppResult<Response> {
    ctx.load_store().await?;
    let title = ctx.t("mailings.unsubscribe.title");
    let mut page = SeoPage::new(title.clone(), "/unsubscribe");
    page.noindex = true;
    page.alternates = Some(Vec::new());
    seo::apply(&mut ctx, page).await?;
    render(&UnsubscribePage {
        ctx,
        title,
        token,
        done,
    })
}

/// `GET /unsubscribe/{token}`.
pub(super) async fn form(
    State(state): State<AppState>,
    tenant: Tenant,
    Path(token): Path<Uuid>,
    ctx: PageCtx,
) -> AppResult<Response> {
    if !mailings::token_exists(&state.pool, tenant.id, token).await? {
        return Err(AppError::NotFound);
    }
    page(ctx, token, false).await
}

/// `POST /unsubscribe/{token}` (CSRF-exempt, see [`crate::csrf`]).
pub(super) async fn submit(
    State(state): State<AppState>,
    tenant: Tenant,
    Path(token): Path<Uuid>,
    ctx: PageCtx,
) -> AppResult<Response> {
    if !mailings::unsubscribe(&state.pool, tenant.id, token).await? {
        return Err(AppError::NotFound);
    }
    page(ctx, token, true).await
}
