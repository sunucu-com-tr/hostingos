//! `/admin/settings/support-bot` — the support bot: off, drafts for the
//! staff, or automatic replies; its name, signature and the company notes it
//! answers from (`support.bot`, see [`crate::support_bot`]).

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use hos_db::repo::support;
use serde_json::json;

use super::{page_chrome, tabs};
use crate::error::AppResult;
use crate::extract::{RequirePermission, perm};
use crate::routes::admin::common::{Audit, FormData, done, failed};
use crate::state::AppState;
use crate::support_bot::{self, BotMode, BotSettings, MAX_KNOWLEDGE};
use crate::tenant::Tenant;
use crate::view::{NavItem, PageCtx, render};

const BACK: &str = "/admin/settings/support-bot";

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(BACK, get(page).post(save))
}

#[derive(Template)]
#[template(path = "admin/settings/support_bot.html")]
struct SupportBotPage {
    ctx: PageCtx,
    tabs: Vec<NavItem>,
    active: String,
    settings: BotSettings,
    mode: &'static str,
    ai_configured: bool,
    /// Last 30 days.
    replied: i64,
    drafted: i64,
    failed: i64,
    max_knowledge: usize,
}
crate::page!(SupportBotPage);

async fn page(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let settings = support_bot::settings(&state, tenant.id).await?;
    let counts = support::bot_run_counts(&state.pool, tenant.id, 30).await?;
    let count = |k: &str| counts.iter().find(|(o, _)| o == k).map_or(0, |(_, n)| *n);
    let ai_configured = state.billing.registry().ai(tenant.id).await?.is_some();
    page_chrome(&mut ctx, &staff, "admin_settings.tabs.support_bot");
    render(&SupportBotPage {
        tabs: tabs(&ctx),
        active: ctx.url(BACK),
        mode: settings.mode.as_str(),
        replied: count("replied"),
        drafted: count("drafted"),
        failed: count("failed"),
        ai_configured,
        max_knowledge: MAX_KNOWLEDGE,
        settings,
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
    let mode = BotMode::parse(form.raw("mode"));
    if mode != BotMode::Off && state.billing.registry().ai(tenant.id).await?.is_none() {
        return Ok(failed(
            &ctx,
            BACK,
            ctx.t("admin_settings.support_bot.no_ai"),
        ));
    }
    let name = form.text("name", 60);
    if name.is_empty() {
        return Ok(failed(
            &ctx,
            BACK,
            ctx.t("admin_settings.support_bot.name_required"),
        ));
    }
    let knowledge: String = form
        .raw("knowledge")
        .replace("\r\n", "\n")
        .trim()
        .chars()
        .take(MAX_KNOWLEDGE)
        .collect();
    let next = BotSettings {
        mode,
        name,
        send_on_medium: form.flag("send_on_medium"),
        signature: form.text("signature", 400),
        knowledge,
        since: String::new(),
    };
    au.log(
        &state,
        "settings.support_bot",
        None,
        json!({"mode": mode.as_str(), "send_on_medium": next.send_on_medium, "knowledge_chars": next.knowledge.chars().count()}),
    )
    .await?;
    support_bot::save_settings(&state, tenant.id, next).await?;
    Ok(done(&ctx, BACK, "admin_settings.support_bot.saved"))
}
