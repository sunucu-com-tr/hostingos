//! `/chat/send` and `/chat/state`: the website chat assistant's widget
//! (`static/js/chat.js`, see [`crate::visitor_chat`]). JSON in, JSON out;
//! `POST` carries the page's CSRF token in `X-CSRF-Token`.

use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use hos_auth::session::{CookieAttributes, build_cookie, cookie_value};
use hos_core::domain::Locale;
use hos_db::repo::chat;
use http::header::{CACHE_CONTROL, COOKIE, SET_COOKIE, USER_AGENT};
use http::{HeaderMap, HeaderValue, StatusCode};
use serde::Deserialize;
use serde_json::json;

use crate::error::AppResult;
use crate::extract::{ClientIp, MaybeUser};
use crate::state::{AppState, check_rate};
use crate::tenant::Tenant;
use crate::visitor_chat::{self, COOKIE as CHAT_COOKIE, Incoming, MAX_MESSAGE, Sent};

fn chat_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .find_map(|h| cookie_value(h, CHAT_COOKIE))
        .map(str::to_owned)
}

fn reply(status: StatusCode, body: serde_json::Value) -> Response {
    let mut res = (status, Json(body)).into_response();
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn conversation(
    state: &AppState,
    tenant: &Tenant,
    session: &chat::ChatSessionRow,
) -> AppResult<serde_json::Value> {
    // Read the row again: the answer may have arrived meanwhile.
    let fresh = chat::get_session(&state.pool, tenant.id, session.id).await?;
    let rows = chat::messages(&state.pool, tenant.id, session.id).await?;
    Ok(json!({
        "messages": visitor_chat::widget_messages(&rows),
        "pending": fresh.as_ref().is_some_and(visitor_chat::pending),
    }))
}

/// `GET /chat/state`: the browser's conversation so far.
pub(super) async fn state(
    State(state): State<AppState>,
    tenant: Tenant,
    headers: HeaderMap,
) -> AppResult<Response> {
    let cfg = visitor_chat::settings(&state, tenant.id).await?;
    if !cfg.enabled {
        return Ok(reply(StatusCode::NOT_FOUND, json!({"error": "off"})));
    }
    let cookie = chat_cookie(&headers);
    match visitor_chat::session_of(&state, tenant.id, cookie.as_deref()).await? {
        Some(s) => Ok(reply(
            StatusCode::OK,
            conversation(&state, &tenant, &s).await?,
        )),
        None => Ok(reply(
            StatusCode::OK,
            json!({"messages": [], "pending": false}),
        )),
    }
}

/// Body of `POST /chat/send`.
#[derive(Debug, Deserialize)]
pub(super) struct SendBody {
    #[serde(default)]
    text: String,
    /// Path of the page the visitor is on.
    #[serde(default)]
    page: String,
    /// The page's language (`<html lang>`).
    #[serde(default)]
    lang: String,
}

/// `POST /chat/send`: stores the message; the answer follows on
/// `/chat/state`.
pub(super) async fn send(
    State(state): State<AppState>,
    tenant: Tenant,
    ip: ClientIp,
    user: MaybeUser,
    headers: HeaderMap,
    Json(body): Json<SendBody>,
) -> AppResult<Response> {
    let cfg = visitor_chat::settings(&state, tenant.id).await?;
    // The assistant is for visitors who are not signed in; customers have
    // the ticket desk.
    if !cfg.enabled || user.authenticated().is_some() {
        return Ok(reply(StatusCode::NOT_FOUND, json!({"error": "off"})));
    }
    let ua = headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if ua.is_empty() || crate::traffic::is_bot(ua) {
        return Ok(reply(StatusCode::FORBIDDEN, json!({"error": "off"})));
    }
    let text: String = body.text.trim().chars().take(MAX_MESSAGE + 1).collect();
    if text.is_empty() || text.chars().count() > MAX_MESSAGE {
        return Ok(reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({"error": "length"}),
        ));
    }
    // The daily part keeps one address from using up the company's allowance.
    if check_rate(&state.limits.chat, &ip.key("chat")).is_err()
        || check_rate(&state.limits.chat_daily, &ip.key("chat-day")).is_err()
    {
        return Ok(reply(
            StatusCode::TOO_MANY_REQUESTS,
            json!({"error": "rate"}),
        ));
    }
    let locale = match body.lang.trim().to_ascii_lowercase().get(..2) {
        Some("tr") => Locale::Tr,
        Some("en") => Locale::En,
        _ => tenant.default_locale,
    };
    let page: String = body
        .page
        .chars()
        .filter(|c| !c.is_control())
        .take(300)
        .collect();
    let cookie = chat_cookie(&headers);
    let sent = visitor_chat::send(
        &state,
        &tenant,
        &cfg,
        cookie.as_deref(),
        &Incoming {
            text: &text,
            page: &page,
            locale,
            ip: ip.0,
            user_agent: ua,
        },
    )
    .await?;
    match sent {
        Sent::Busy => Ok(reply(StatusCode::CONFLICT, json!({"error": "busy"}))),
        Sent::Accepted { session, cookie } => {
            let mut res = reply(
                StatusCode::OK,
                conversation(&state, &tenant, &session).await?,
            );
            if let Some(value) = cookie {
                let c = build_cookie(
                    CHAT_COOKIE,
                    &value,
                    &CookieAttributes {
                        secure: state.web.secure,
                        max_age_secs: Some(30 * 24 * 3600),
                        ..CookieAttributes::default()
                    },
                    chrono::Utc::now(),
                );
                if let Ok(v) = HeaderValue::from_str(&c) {
                    res.headers_mut().append(SET_COOKIE, v);
                }
            }
            Ok(res)
        }
    }
}
