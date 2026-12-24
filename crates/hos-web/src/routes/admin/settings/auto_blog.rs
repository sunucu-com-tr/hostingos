//! `/admin/settings/auto-blog` — the automatic blog writer: at the hours
//! picked here one post is written with the company's own AI integration
//! (its API key, its bill) and published or left as a draft. The settings
//! and the last outcome live in `blog.auto*` (see `hos_billing::auto_blog`).

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{get, post};
use hos_billing::auto_blog::{
    AutoBlogSettings, AutoBlogStatus, MAX_TIMES, WORDS, parse_times, parse_topics,
};
use hos_billing::jobs::{self as bjobs, JobKind, JobRequest, TenantPayload};
use serde_json::json;

use super::{page_chrome, tabs};
use crate::error::AppResult;
use crate::extract::{RequirePermission, perm};
use crate::routes::admin::common::{self, Audit, FormData, done, failed};
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::view::{NavItem, PageCtx, render};

const BACK: &str = "/admin/settings/auto-blog";

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(BACK, get(page).post(save))
        .route("/admin/settings/auto-blog/run", post(run_now))
}

#[derive(Template)]
#[template(path = "admin/settings/auto_blog.html")]
struct AutoBlogPage {
    ctx: PageCtx,
    tabs: Vec<NavItem>,
    active: String,
    status: AutoBlogStatus,
    times: String,
    topics: String,
    /// Last attempt, formatted (empty = never).
    last_run: String,
    max_times: usize,
}
crate::page!(AutoBlogPage);

async fn page(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let status = state.billing.auto_blog_status(tenant.id).await?;
    let last_run = chrono::DateTime::parse_from_rfc3339(&status.state.at)
        .map(|t| ctx.datetime(&t.with_timezone(&chrono::Utc)))
        .unwrap_or_default();
    page_chrome(&mut ctx, &staff, "admin_settings.tabs.auto_blog");
    render(&AutoBlogPage {
        tabs: tabs(&ctx),
        active: ctx.url(BACK),
        times: status.settings.times.join(", "),
        topics: status.settings.topics.join("\n"),
        last_run,
        max_times: MAX_TIMES,
        status,
        ctx,
    })
}

async fn save(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
    form: FormData,
) -> AppResult<Response> {
    let Some(times) = parse_times(form.raw("times")) else {
        return Ok(failed(
            &ctx,
            BACK,
            ctx.tv("admin_settings.auto_blog.times_invalid", "max", MAX_TIMES),
        ));
    };
    let words = match form.int("words") {
        Ok(Some(w)) => u32::try_from(w).ok().filter(|w| WORDS.contains(w)),
        _ => None,
    };
    let Some(words) = words else {
        return Ok(failed(
            &ctx,
            BACK,
            ctx.t("admin_settings.auto_blog.words_invalid"),
        ));
    };
    let enabled = form.flag("enabled");
    if enabled
        && !state
            .billing
            .auto_blog_status(tenant.id)
            .await?
            .ai_configured
    {
        return Ok(failed(&ctx, BACK, ctx.t("admin_settings.auto_blog.no_ai")));
    }
    let settings = AutoBlogSettings {
        enabled,
        times,
        publish: form.raw("mode") != "draft",
        words,
        category: form.text("category", 60),
        audience: form.text("audience", 200),
        topics: parse_topics(form.raw("topics")),
    };
    state.billing.auto_blog_save(tenant.id, &settings).await?;
    au.log(
        &state,
        "settings.auto_blog",
        None,
        json!({
            "enabled": settings.enabled,
            "times": settings.times,
            "publish": settings.publish,
            "topics": settings.topics.len(),
        }),
    )
    .await?;
    Ok(done(&ctx, BACK, "admin_settings.auto_blog.saved"))
}

/// Queues one post now (at most one a minute).
async fn run_now(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
) -> AppResult<Response> {
    if let Err(e) = state.billing.auto_blog_request(tenant.id).await {
        return common::outcome(
            &ctx,
            BACK,
            Err::<(), _>(e),
            "admin_settings.auto_blog.queued",
        );
    }
    let mut conn = state.pool.acquire().await?;
    let req = JobRequest::new(
        JobKind::AutoBlog,
        Some(tenant.id),
        &TenantPayload::default(),
    )
    .dedupe(format!(
        "auto-blog:{}:{}",
        tenant.id,
        chrono::Utc::now().timestamp() / 60
    ));
    bjobs::enqueue(&mut conn, req).await?;
    au.log(&state, "settings.auto_blog_run", None, json!({}))
        .await?;
    Ok(done(&ctx, BACK, "admin_settings.auto_blog.queued"))
}
