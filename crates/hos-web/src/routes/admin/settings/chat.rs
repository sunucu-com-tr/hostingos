//! `/admin/settings/chat` — the website chat assistant: on or off, its name,
//! first message, the company notes it answers from and its limits
//! (`chat.widget`, see [`crate::visitor_chat`]).

use askama::Template;
use axum::Router;
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use serde_json::json;

use super::{page_chrome, tabs};
use crate::error::AppResult;
use crate::extract::{RequirePermission, perm};
use crate::routes::admin::common::{Audit, FormData, done, failed};
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::view::{NavItem, PageCtx, render};
use crate::visitor_chat::{self, ChatSettings, MAX_KNOWLEDGE};

const BACK: &str = "/admin/settings/chat";

pub(super) fn routes() -> Router<AppState> {
    Router::new().route(BACK, get(page).post(save))
}

#[derive(Template)]
#[template(path = "admin/settings/chat.html")]
struct ChatSettingsPage {
    ctx: PageCtx,
    tabs: Vec<NavItem>,
    active: String,
    settings: ChatSettings,
    ai_configured: bool,
    /// Visitor messages in the last 24 hours.
    today: i64,
    max_knowledge: usize,
}
crate::page!(ChatSettingsPage);

async fn page(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let settings = visitor_chat::settings(&state, tenant.id).await?;
    let today = hos_db::repo::chat::visitor_messages_today(&state.pool, tenant.id).await?;
    let ai_configured = state.billing.registry().ai(tenant.id).await?.is_some();
    page_chrome(&mut ctx, &staff, "admin_settings.tabs.chat");
    render(&ChatSettingsPage {
        tabs: tabs(&ctx),
        active: ctx.url(BACK),
        ai_configured,
        today,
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
    let enabled = form.flag("enabled");
    if enabled && state.billing.registry().ai(tenant.id).await?.is_none() {
        return Ok(failed(&ctx, BACK, ctx.t("chat.settings.no_ai")));
    }
    let name = form.text("name", 60);
    if name.is_empty() {
        return Ok(failed(&ctx, BACK, ctx.t("chat.settings.name_required")));
    }
    let knowledge: String = form
        .raw("knowledge")
        .replace("\r\n", "\n")
        .trim()
        .chars()
        .take(MAX_KNOWLEDGE)
        .collect();
    let number = |key: &str, default: u32, max: u32| {
        form.raw(key)
            .trim()
            .parse::<u32>()
            .map_or(default, |n| n.min(max))
    };
    let model = form.text("model", 80);
    if !model
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
    {
        return Ok(failed(&ctx, BACK, ctx.t("chat.settings.model_invalid")));
    }
    let next = ChatSettings {
        enabled,
        name,
        greeting: form.text("greeting", 400),
        knowledge,
        ask_contact: form.flag("ask_contact"),
        daily_limit: number("daily_limit", 300, 5000).max(1),
        model,
        retention_days: number("retention_days", 180, 3650),
    };
    au.log(
        &state,
        "settings.chat",
        None,
        json!({"enabled": next.enabled, "ask_contact": next.ask_contact, "daily_limit": next.daily_limit, "retention_days": next.retention_days, "knowledge_chars": next.knowledge.chars().count()}),
    )
    .await?;
    visitor_chat::save_settings(&state, tenant.id, &next).await?;
    Ok(done(&ctx, BACK, "chat.settings.saved"))
}
