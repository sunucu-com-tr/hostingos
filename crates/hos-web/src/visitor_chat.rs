//! The website chat assistant: answers visitors who are not signed in with
//! the company's AI integration and keeps every conversation for the staff.
//!
//! * The widget (`static/js/chat.js`, on storefront pages of a company whose
//!   assistant is on) talks to `POST /chat/send` and `GET /chat/state`
//!   (`routes::storefront::chat`). A conversation belongs to the browser
//!   that holds its `hos_chat` cookie (`<id>.<token>`, HttpOnly).
//! * [`send`] stores the visitor's message and starts [`answer`] in the
//!   background; the widget polls until the answer is there.
//! * The model gets the catalogue with prices, the company's own notes
//!   (`chat.widget` → `knowledge`), matching knowledge-base articles and the
//!   conversation (`AiTasks::visitor_chat`: no invented prices or links). It
//!   has no tools and sees no account data.
//! * When the visitor leaves contact details or asks for a person, the staff
//!   are notified once; conversations are listed under
//!   `/admin/support/chats`.
//!
//! Limits (an anonymous visitor spends the company's AI allowance): message
//! length, messages per conversation, per IP (`limits.chat`) and per company
//! per day (`daily_limit`); one answer at a time per conversation.

use std::net::IpAddr;

use hos_core::domain::Locale;
use hos_core::ids::TenantId;
use hos_db::repo::chat::{self, BotAnswer, ChatMessageRow, ChatSessionRow, NewChatSession};
use hos_db::repo::{catalog, platform};
use hos_seo::ai_tasks::{AiTasks, ChatContext, ChatTurn, KbSnippet, TaskOptions};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::error::AppResult;
use crate::routes::admin::common::ellipsis;
use crate::state::AppState;
use crate::tenant::Tenant;

/// `tenant_settings` key of [`ChatSettings`].
pub const SETTINGS_KEY: &str = "chat.widget";
/// Cookie that ties a browser to its conversation.
pub const COOKIE: &str = "hos_chat";
/// Longest company notes kept.
pub const MAX_KNOWLEDGE: usize = 20_000;
/// Longest visitor message.
pub const MAX_MESSAGE: usize = 1000;
/// Visitor messages per conversation.
pub const MAX_PER_SESSION: i32 = 40;
/// An answer that takes longer than this is given up (seconds).
pub const STALE_SECS: i32 = 180;
const MAX_CATALOGUE: usize = 45_000;

/// `chat.widget`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatSettings {
    pub enabled: bool,
    /// Name shown in the widget.
    pub name: String,
    /// First message shown when the widget opens.
    pub greeting: String,
    /// The company's own notes: what the assistant knows and how it answers.
    pub knowledge: String,
    /// May ask for a name and an e-mail address or phone number.
    pub ask_contact: bool,
    /// Visitor messages answered per day (all visitors together).
    pub daily_limit: u32,
    /// Model override for chat answers (empty = the integration's model).
    pub model: String,
    /// Conversations are deleted this many days after their last message
    /// (0 = kept).
    pub retention_days: u32,
}

impl Default for ChatSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            name: "Satış Asistanı".into(),
            greeting: "Merhaba! Ürünlerimiz ve hizmetlerimiz hakkında sorularınızı yanıtlayabilirim. Size nasıl yardımcı olabilirim?".into(),
            knowledge: String::new(),
            ask_contact: true,
            daily_limit: 300,
            model: String::new(),
            retention_days: 180,
        }
    }
}

/// The stored settings (defaults when none).
pub async fn settings(state: &AppState, tenant_id: TenantId) -> AppResult<ChatSettings> {
    Ok(platform::get_setting(&state.pool, tenant_id, SETTINGS_KEY)
        .await?
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

/// Stores the settings (the widget's cached switch is dropped).
pub async fn save_settings(
    state: &AppState,
    tenant_id: TenantId,
    next: &ChatSettings,
) -> AppResult<()> {
    platform::set_setting(&state.pool, tenant_id, SETTINGS_KEY, &json!(next)).await?;
    crate::traffic::invalidate(tenant_id);
    Ok(())
}

/// The conversation a `hos_chat` cookie value belongs to.
pub async fn session_of(
    state: &AppState,
    tenant_id: TenantId,
    cookie: Option<&str>,
) -> AppResult<Option<ChatSessionRow>> {
    let Some((id, token)) = cookie.and_then(|c| c.split_once('.')) else {
        return Ok(None);
    };
    let Ok(id) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    Ok(chat::get_session(&state.pool, tenant_id, id)
        .await?
        .filter(|s| hos_core::crypto::verify_token_hash(token, &s.token_hash)))
}

/// Whether an answer is still being written for `s`.
pub fn pending(s: &ChatSessionRow) -> bool {
    s.pending_since
        .is_some_and(|t| chrono::Utc::now() - t < chrono::Duration::seconds(i64::from(STALE_SECS)))
}

/// A visitor message as it arrives.
#[derive(Debug, Clone)]
pub struct Incoming<'a> {
    pub text: &'a str,
    pub page: &'a str,
    pub locale: Locale,
    pub ip: IpAddr,
    pub user_agent: &'a str,
}

/// What [`send`] did.
#[derive(Debug)]
pub enum Sent {
    /// Stored; the answer is on its way. `cookie` is set for a new
    /// conversation.
    Accepted {
        session: Box<ChatSessionRow>,
        cookie: Option<String>,
    },
    /// An answer to the previous message is still being written.
    Busy,
}

fn fixed(locale: Locale, tr: &str, en: &str) -> String {
    match locale {
        Locale::Tr => tr.to_owned(),
        Locale::En => en.to_owned(),
    }
}

/// Stores the visitor's message and starts the answer. The caller has
/// checked that the assistant is on, the per-IP limit and the text length.
pub async fn send(
    state: &AppState,
    tenant: &Tenant,
    cfg: &ChatSettings,
    cookie: Option<&str>,
    msg: &Incoming<'_>,
) -> AppResult<Sent> {
    let mut new_cookie = None;
    let session = match session_of(state, tenant.id, cookie).await? {
        Some(s) => s,
        None => {
            let token = hos_core::crypto::generate_token();
            let s = chat::create_session(
                &state.pool,
                tenant.id,
                &NewChatSession {
                    token_hash: &hos_core::crypto::hash_token(&token),
                    locale: msg.locale.as_str(),
                    first_page: msg.page,
                    ip: Some(msg.ip),
                    user_agent: msg.user_agent,
                },
            )
            .await?;
            new_cookie = Some(format!("{}.{token}", s.id));
            s
        }
    };
    let mut conn = state.pool.acquire().await?;
    if !chat::add_visitor_message(&mut conn, tenant.id, session.id, msg.text, STALE_SECS).await? {
        return Ok(Sent::Busy);
    }
    // Over a limit: a fixed answer, no model call.
    let over_session = session.visitor_messages >= MAX_PER_SESSION;
    let over_day = !over_session
        && chat::visitor_messages_today(&mut *conn, tenant.id).await?
            > i64::from(cfg.daily_limit.max(1));
    if over_session || over_day {
        let contact = contact_url(state, tenant, msg.locale).await?;
        let body = if over_session {
            fixed(
                msg.locale,
                &format!(
                    "Bu sohbet için ileti sınırına ulaştık. Devamı için lütfen iletişim sayfamızdan yazın: {contact}"
                ),
                &format!(
                    "This conversation has reached its message limit. Please continue through our contact page: {contact}"
                ),
            )
        } else {
            fixed(
                msg.locale,
                &format!(
                    "Şu anda çok yoğunuz ve sohbet asistanı yanıt veremiyor. Lütfen iletişim sayfamızdan yazın, ekibimiz size dönsün: {contact}"
                ),
                &format!(
                    "The chat assistant is very busy and cannot answer right now. Please write to us through the contact page and our team will get back to you: {contact}"
                ),
            )
        };
        chat::add_bot_answer(
            &mut conn,
            tenant.id,
            session.id,
            &BotAnswer {
                body: &body,
                ..BotAnswer::default()
            },
        )
        .await?;
        return Ok(Sent::Accepted {
            session: Box::new(session),
            cookie: new_cookie,
        });
    }
    drop(conn);

    let (state2, tenant2, cfg2) = (state.clone(), tenant.clone(), cfg.clone());
    let (sid, locale, page) = (session.id, msg.locale, msg.page.to_owned());
    tokio::spawn(async move {
        if let Err(e) = answer(&state2, &tenant2, &cfg2, sid, locale, &page).await {
            tracing::warn!(error = %e, session = %sid, "chat assistant could not answer");
        }
    });
    Ok(Sent::Accepted {
        session: Box::new(session),
        cookie: new_cookie,
    })
}

async fn origin(state: &AppState, tenant_id: TenantId) -> AppResult<String> {
    Ok(state
        .billing
        .tenant_url(tenant_id)
        .await?
        .trim_end_matches('/')
        .to_owned())
}

fn local(tenant: &Tenant, path: &str, locale: Locale) -> String {
    crate::locale::localize_path(path, locale, tenant.default_locale)
}

async fn contact_url(state: &AppState, tenant: &Tenant, locale: Locale) -> AppResult<String> {
    Ok(format!(
        "{}{}",
        origin(state, tenant.id).await?,
        local(tenant, "/contact", locale)
    ))
}

/// The catalogue as text: one snippet per product group, with every
/// orderable product, its features and prices.
pub async fn catalogue(
    state: &AppState,
    tenant: &Tenant,
    origin: &str,
    locale: Locale,
) -> AppResult<Vec<KbSnippet>> {
    use crate::routes::storefront::{localized, localized_features};
    let currency = tenant.default_currency;
    let groups = catalog::catalog(&state.pool, tenant.id, currency, false).await?;
    let default = tenant.default_locale;
    let mut out = Vec::new();
    let mut used = 0;
    for g in &groups {
        let group_url = format!(
            "{origin}{}",
            local(tenant, &format!("/{}", g.group.slug), locale)
        );
        let mut text = String::new();
        let tagline = localized(
            g.group.tagline.as_deref().unwrap_or_default(),
            &g.group.translations,
            locale,
            default,
            "tagline",
        );
        if !tagline.is_empty() {
            text.push_str(&tagline);
            text.push('\n');
        }
        for p in g.products.iter().filter(|p| p.product.is_orderable()) {
            let name = localized(
                &p.product.name,
                &p.product.translations,
                locale,
                default,
                "name",
            );
            let url = format!(
                "{origin}{}",
                local(
                    tenant,
                    &format!("/{}/{}", g.group.slug, p.product.slug),
                    locale
                )
            );
            let prices: Vec<String> = p
                .prices
                .iter()
                .map(|t| {
                    let mut s = format!(
                        "{}: {}",
                        hos_seo::llms::cycle_label(t.billing_cycle, locale),
                        crate::i18n::format_money(t.price, currency, locale)
                    );
                    if !t.setup_fee.is_zero() {
                        s.push_str(&format!(
                            " (+ {} {})",
                            crate::i18n::format_money(t.setup_fee, currency, locale),
                            fixed(locale, "kurulum", "setup")
                        ));
                    }
                    s
                })
                .collect();
            let tagline = localized(
                p.product.tagline.as_deref().unwrap_or_default(),
                &p.product.translations,
                locale,
                default,
                "tagline",
            );
            let features = localized_features(p, locale, default);
            text.push_str(&format!("\n- {name} — {url}\n"));
            if !tagline.is_empty() {
                text.push_str(&format!("  {tagline}\n"));
            }
            if !features.is_empty() {
                text.push_str(&format!("  {}\n", ellipsis(&features.join("; "), 600)));
            }
            text.push_str(&format!(
                "  {}: {}\n",
                fixed(locale, "Fiyat", "Price"),
                if prices.is_empty() {
                    fixed(locale, "sitede belirtilmemiş", "not listed")
                } else {
                    prices.join(" | ")
                }
            ));
        }
        used += text.len();
        if used > MAX_CATALOGUE {
            break;
        }
        out.push(KbSnippet {
            title: format!(
                "{}: {}",
                fixed(locale, "Ürün grubu", "Product group"),
                localized(
                    &g.group.name,
                    &g.group.translations,
                    locale,
                    default,
                    "name"
                )
            ),
            url: group_url,
            content: text,
        });
    }
    Ok(out)
}

/// Writes the assistant's answer to the conversation's latest visitor
/// message (a fixed apology when the model cannot be reached).
pub async fn answer(
    state: &AppState,
    tenant: &Tenant,
    cfg: &ChatSettings,
    session_id: Uuid,
    locale: Locale,
    page: &str,
) -> AppResult<()> {
    let origin = origin(state, tenant.id).await?;
    let contact = format!("{origin}{}", local(tenant, "/contact", locale));
    let out = generate(
        state, tenant, cfg, session_id, locale, page, &origin, &contact,
    )
    .await;
    let mut conn = state.pool.acquire().await?;
    let Some(before) = chat::get_session(&mut *conn, tenant.id, session_id).await? else {
        return Ok(());
    };
    match out {
        Ok(a) => {
            let email = Some(a.visitor_email.clone())
                .filter(|e| crate::forms::valid_email(e))
                .unwrap_or_default();
            chat::add_bot_answer(
                &mut conn,
                tenant.id,
                session_id,
                &BotAnswer {
                    body: &a.reply,
                    name: &a.visitor_name,
                    email: &email,
                    phone: &a.visitor_phone,
                    wants_human: a.wants_human,
                },
            )
            .await?;
            // Tell the staff once: when contact details first appear, or
            // when a person is first asked for.
            let new_contact =
                !before.has_contact() && (!email.is_empty() || !a.visitor_phone.is_empty());
            let new_request = !before.wants_human && a.wants_human && !before.has_contact();
            if new_contact || new_request {
                let who = [
                    a.visitor_name.as_str(),
                    email.as_str(),
                    a.visitor_phone.as_str(),
                ]
                .iter()
                .filter(|v| !v.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" · ");
                let (tr, en) = if new_contact {
                    (
                        "Sohbet asistanına iletişim bilgisi bırakıldı",
                        "A visitor left contact details in the chat",
                    )
                } else {
                    (
                        "Sohbette bir ziyaretçi yetkiliyle görüşmek istiyor",
                        "A chat visitor is asking for a person",
                    )
                };
                let body = new_contact.then(|| hos_billing::notify::StaffText::same(who));
                state
                    .billing
                    .notify_staff(
                        &mut conn,
                        tenant.id,
                        "chat.lead",
                        &hos_billing::notify::StaffText::new(tr, en),
                        body.as_ref(),
                        Some(&format!("/admin/support/chats/{session_id}")),
                        &json!({"session_id": session_id}),
                    )
                    .await?;
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, session = %session_id, "chat answer failed");
            let body = fixed(
                locale,
                &format!(
                    "Şu anda yanıt veremiyorum, özür dilerim. Sorunuzu iletişim sayfamızdan iletebilirsiniz; ekibimiz size dönecektir: {contact}"
                ),
                &format!(
                    "I am sorry, I cannot answer right now. You can send your question through our contact page and our team will get back to you: {contact}"
                ),
            );
            chat::add_bot_answer(
                &mut conn,
                tenant.id,
                session_id,
                &BotAnswer {
                    body: &body,
                    ..BotAnswer::default()
                },
            )
            .await?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn generate(
    state: &AppState,
    tenant: &Tenant,
    cfg: &ChatSettings,
    session_id: Uuid,
    locale: Locale,
    page: &str,
    origin: &str,
    contact: &str,
) -> AppResult<hos_seo::ai_tasks::ChatAnswer> {
    let Some((_, provider)) = state.billing.registry().ai(tenant.id).await? else {
        return Err(
            hos_core::CoreError::Validation("no AI integration is configured".into()).into(),
        );
    };
    let rows = chat::messages(&state.pool, tenant.id, session_id).await?;
    let thread: Vec<ChatTurn> = rows
        .iter()
        .rev()
        .take(16)
        .rev()
        .map(|m| ChatTurn {
            visitor: m.role == "visitor",
            body: ellipsis(&m.body, 1500),
        })
        .collect();
    let last = thread.last().map(|m| m.body.clone()).unwrap_or_default();

    let mut knowledge = Vec::new();
    if !cfg.knowledge.trim().is_empty() {
        knowledge.push(KbSnippet {
            title: "Company notes and answering rules (follow these)".into(),
            url: contact.to_owned(),
            content: ellipsis(cfg.knowledge.trim(), MAX_KNOWLEDGE),
        });
    }
    knowledge.extend(catalogue(state, tenant, origin, locale).await?);
    knowledge
        .extend(crate::support_bot::kb_snippets(state, tenant, origin, locale, "", &last).await?);

    let tasks = AiTasks::with_options(
        provider,
        TaskOptions {
            model: Some(cfg.model.trim().to_owned()).filter(|m| !m.is_empty()),
            user_id: Some(format!("chat-{session_id}")),
            max_tokens: Some(1500),
            ..TaskOptions::default()
        },
    );
    let out = tasks
        .visitor_chat(
            &thread,
            &knowledge,
            &ChatContext {
                company: tenant.display_name().to_owned(),
                assistant_name: cfg.name.clone(),
                contact_url: contact.to_owned(),
                login_url: format!("{origin}{}", local(tenant, "/auth/login", locale)),
                page: page.to_owned(),
                ask_contact: cfg.ask_contact,
            },
            locale,
        )
        .await
        .map_err(|e| hos_core::CoreError::Validation(e.to_string()))?;
    Ok(out.value)
}

/// A message as the widget shows it.
#[derive(Debug, Clone, Serialize)]
pub struct WidgetMessage {
    /// `visitor` | `bot`.
    pub role: String,
    /// Visitor text as written; the assistant's answer as safe HTML.
    pub text: String,
    pub html: String,
}

/// The widget's view of a conversation.
pub fn widget_messages(rows: &[ChatMessageRow]) -> Vec<WidgetMessage> {
    rows.iter()
        .map(|m| {
            let bot = m.role == "bot";
            WidgetMessage {
                role: m.role.clone(),
                text: if bot { String::new() } else { m.body.clone() },
                html: if bot {
                    crate::markdown::render_without_images(&m.body)
                } else {
                    String::new()
                },
            }
        })
        .collect()
}

/// Deletes conversations past their company's retention period (called
/// hourly by the support bot's loop).
pub async fn prune(state: &AppState) -> AppResult<u64> {
    Ok(chat::prune_expired(&state.pool).await?)
}
