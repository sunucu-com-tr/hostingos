//! `/admin/support/chats` — the website chat assistant's conversations
//! ([`crate::visitor_chat`]): list, one conversation, delete.

use askama::Template;
use axum::Router;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use hos_db::repo::chat::{self, ChatListRow, ChatMessageRow, ChatSessionRow};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::common::{self, Audit, done};
use crate::error::{AppError, AppResult};
use crate::extract::{RequirePermission, perm};
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::view::{PageCtx, render};

const BACK: &str = "/admin/support/chats";

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(BACK, get(list))
        .route("/admin/support/chats/{id}", get(show))
        .route("/admin/support/chats/{id}/delete", post(delete))
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    #[serde(default)]
    show: String,
}

#[derive(Template)]
#[template(path = "admin/chats.html")]
struct ListPage {
    ctx: PageCtx,
    rows: Vec<ChatListRow>,
    all: bool,
    enabled: bool,
}
crate::page!(ListPage);

impl ListPage {
    fn who(&self, s: &ChatSessionRow) -> String {
        let parts: Vec<&str> = [&s.visitor_name, &s.visitor_email, &s.visitor_phone]
            .into_iter()
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .collect();
        if parts.is_empty() {
            self.t("chat.admin.anonymous")
        } else {
            parts.join(" · ")
        }
    }
}

async fn list(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SupportView>,
    Query(q): Query<ListQuery>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let all = q.show == "all";
    let rows = chat::list_sessions(&state.pool, tenant.id, !all, 300).await?;
    let enabled = crate::visitor_chat::settings(&state, tenant.id)
        .await?
        .enabled;
    let title = ctx.t("chat.admin.title");
    common::page(&mut ctx, &staff, &title, &[]);
    render(&ListPage {
        ctx,
        rows,
        all,
        enabled,
    })
}

#[derive(Template)]
#[template(path = "admin/chat.html")]
struct ShowPage {
    ctx: PageCtx,
    s: ChatSessionRow,
    messages: Vec<(ChatMessageRow, String)>,
}
crate::page!(ShowPage);

async fn show(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SupportView>,
    Path(id): Path<Uuid>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let Some(s) = chat::get_session(&state.pool, tenant.id, id).await? else {
        return Err(AppError::NotFound);
    };
    chat::mark_seen(&state.pool, tenant.id, id).await?;
    let messages = chat::messages(&state.pool, tenant.id, id)
        .await?
        .into_iter()
        .map(|m| {
            let html = if m.role == "bot" {
                crate::markdown::render_without_images(&m.body)
            } else {
                String::new()
            };
            (m, html)
        })
        .collect();
    let title = ctx.t("chat.admin.conversation");
    common::page(&mut ctx, &staff, &title, &[("chat.admin.title", BACK)]);
    render(&ShowPage { ctx, s, messages })
}

async fn delete(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::SupportManage>,
    au: Audit,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
) -> AppResult<Response> {
    if !chat::delete_session(&state.pool, tenant.id, id).await? {
        return Err(AppError::NotFound);
    }
    au.log(&state, "chat.delete", None, json!({"session_id": id}))
        .await?;
    Ok(done(&ctx, BACK, "chat.admin.deleted"))
}
