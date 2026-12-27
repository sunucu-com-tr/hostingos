//! The support bot: answers customer messages on tickets with the company's
//! AI integration.
//!
//! Every minute [`run`] looks for the newest customer message of each ticket
//! that waits for staff (`support::bot_candidates`), in the companies whose
//! bot is on. For each one the model gets the thread, the company's own
//! notes (`support.bot` → `knowledge`), matching knowledge-base articles and
//! a summary of the customer's services, and drafts a reply
//! (`AiTasks::support_reply_draft`, which refuses links and figures that are
//! not in those sources).
//!
//! * mode `auto`: a draft the model is sure enough about (and that needs no
//!   human decision) is sent as the reply, by the usual `ticket_reply`
//!   e-mail too; anything else becomes a staff-only note.
//! * mode `draft`: the draft is always a staff-only note.
//!
//! A message is handled once (`ticket_bot_runs`), whatever happens.

use std::sync::Arc;
use std::time::Duration;

use hos_core::domain::{Locale, UserKind};
use hos_core::ids::{TenantId, TicketId, TicketMessageId};
use hos_db::enums::{AuthorKind, MessageSource};
use hos_db::repo::support::{self, NewTicketMessage, TicketRow};
use hos_db::repo::{clients, content as content_repo, identity, platform, services};
use hos_seo::ai_tasks::{
    AiTasks, KbSnippet, Level, SupportContext, SupportDraft, TicketAuthor, TicketMessage,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::AppResult;
use crate::mail::{self, Recipient};
use crate::routes::admin::common::ellipsis;
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::worker::ShutdownSignal;

/// `tenant_settings` key of [`BotSettings`].
pub const SETTINGS_KEY: &str = "support.bot";
/// Longest company notes kept.
pub const MAX_KNOWLEDGE: usize = 20_000;
const INTERVAL: Duration = Duration::from_secs(60);
const PER_PASS: i64 = 3;

/// What the bot does with a customer message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotMode {
    /// Nothing.
    #[default]
    Off,
    /// Leaves its answer as a staff-only note.
    Draft,
    /// Sends the answer when it is sure, otherwise leaves a note.
    Auto,
}

impl BotMode {
    /// `off` | `draft` | `auto`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Draft => "draft",
            Self::Auto => "auto",
        }
    }

    /// Parses a form value (anything else = off).
    pub fn parse(s: &str) -> Self {
        match s {
            "draft" => Self::Draft,
            "auto" => Self::Auto,
            _ => Self::Off,
        }
    }
}

/// `support.bot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BotSettings {
    pub mode: BotMode,
    /// Name the customer sees on the bot's replies.
    pub name: String,
    /// Sends on medium confidence too (`false` = only on high).
    pub send_on_medium: bool,
    /// Line added under every reply the bot sends.
    pub signature: String,
    /// The company's own notes: what the bot knows and how it must answer.
    pub knowledge: String,
    /// Only messages written after this moment are answered (RFC 3339; set
    /// when the bot is switched on).
    pub since: String,
}

impl Default for BotSettings {
    fn default() -> Self {
        Self {
            mode: BotMode::Off,
            name: "Destek Asistanı".into(),
            send_on_medium: false,
            signature: "Bu yanıt otomatik destek asistanı tarafından hazırlandı. Sorununuz çözülmediyse bu talebi yanıtlamanız yeterli; ekibimiz devralır.".into(),
            knowledge: String::new(),
            since: String::new(),
        }
    }
}

/// The stored settings (defaults when none).
pub async fn settings(state: &AppState, tenant_id: TenantId) -> AppResult<BotSettings> {
    Ok(platform::get_setting(&state.pool, tenant_id, SETTINGS_KEY)
        .await?
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default())
}

/// Stores the settings; switching the bot on (from off) starts it at "now",
/// so tickets that were already waiting are left to the staff.
pub async fn save_settings(
    state: &AppState,
    tenant_id: TenantId,
    mut next: BotSettings,
) -> AppResult<()> {
    let before = settings(state, tenant_id).await?;
    next.since = if next.mode == BotMode::Off {
        String::new()
    } else if before.mode == BotMode::Off || before.since.is_empty() {
        chrono::Utc::now().to_rfc3339()
    } else {
        before.since
    };
    platform::set_setting(&state.pool, tenant_id, SETTINGS_KEY, &json!(next)).await?;
    Ok(())
}

/// The background loop (ends when `signal` fires).
pub async fn run(state: AppState, signal: ShutdownSignal) {
    let mut tick = tokio::time::interval(INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut ticks = 0u32;
    loop {
        tokio::select! {
            () = signal.clone().wait() => break,
            _ = tick.tick() => {}
        }
        // Hourly: website chat conversations past their retention period.
        if ticks.is_multiple_of(60) {
            match crate::visitor_chat::prune(&state).await {
                Ok(n) if n > 0 => tracing::info!(deleted = n, "old chat conversations deleted"),
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "chat conversation cleanup failed"),
            }
        }
        ticks = ticks.wrapping_add(1);
        match pass(&state).await {
            Ok(n) if n > 0 => tracing::info!(handled = n, "support bot pass"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "support bot pass failed"),
        }
    }
}

/// One pass: handles up to a few waiting messages; returns how many.
pub async fn pass(state: &AppState) -> AppResult<usize> {
    let mut handled = 0;
    for c in support::bot_candidates(&state.pool, PER_PASS).await? {
        if !support::claim_bot_run(&state.pool, c.tenant_id, c.ticket_id, c.message_id).await? {
            continue;
        }
        let (outcome, detail) = match handle(state, c.tenant_id, c.ticket_id, c.message_id).await {
            Ok(done) => done,
            Err(e) => {
                tracing::warn!(error = %e, ticket = %c.ticket_id, "support bot could not answer");
                ("failed", e.to_string())
            }
        };
        support::finish_bot_run(&state.pool, c.message_id, outcome, &detail).await?;
        handled += 1;
    }
    Ok(handled)
}

async fn recipient(
    state: &AppState,
    tenant: &Tenant,
    t: &TicketRow,
) -> AppResult<Option<(Recipient, Locale)>> {
    if let Some(uid) = t.user_id
        && let Some(u) = identity::get_user(&state.pool, tenant.id, uid).await?
        && u.kind == UserKind::Client
    {
        let mut r = Recipient::new(u.email.clone(), Some(u.display_name()));
        r.user_id = Some(u.id);
        r.client_id = t.client_id;
        return Ok(Some((r, u.locale)));
    }
    if let Some(cid) = t.client_id
        && let Some(c) = clients::get_client(&state.pool, tenant.id, cid).await?
    {
        let mut r = Recipient::new(c.email.clone(), Some(c.display_name()));
        r.client_id = Some(c.id);
        return Ok(Some((r, c.locale)));
    }
    Ok(t.guest_email.clone().map(|e| {
        (
            Recipient::new(e, t.guest_name.clone()),
            tenant.default_locale,
        )
    }))
}

/// Knowledge-base articles matching the subject and the last message.
pub(crate) async fn kb_snippets(
    state: &AppState,
    tenant: &Tenant,
    origin: &str,
    locale: Locale,
    subject: &str,
    last: &str,
) -> AppResult<Vec<KbSnippet>> {
    let mut words: Vec<String> = subject
        .split(|c: char| !c.is_alphanumeric())
        .chain(last.split(|c: char| !c.is_alphanumeric()).take(40))
        .filter(|w| w.chars().count() >= 5)
        .map(str::to_lowercase)
        .collect();
    words.dedup();
    let mut found: Vec<content_repo::KbArticleRow> = Vec::new();
    for w in words.iter().take(12) {
        for a in content_repo::search_kb(&state.pool, tenant.id, locale, w, 3).await? {
            if !found.iter().any(|f| f.id == a.id) {
                found.push(a);
            }
        }
        if found.len() >= 4 {
            break;
        }
    }
    Ok(found
        .into_iter()
        .take(4)
        .map(|a| KbSnippet {
            url: format!(
                "{origin}{}",
                crate::locale::localize_path(
                    &format!("/kb/{}", a.slug),
                    locale,
                    tenant.default_locale
                )
            ),
            title: a.title,
            content: ellipsis(&crate::markdown::plain_text(&a.body), 1500),
        })
        .collect())
}

/// Whether the bot may send this draft itself.
fn may_send(settings: &BotSettings, draft: &SupportDraft, verified_sender: bool) -> bool {
    settings.mode == BotMode::Auto
        && verified_sender
        && !draft.needs_human
        && match draft.confidence {
            Level::High => true,
            Level::Medium => settings.send_on_medium,
            Level::Low => false,
        }
}

async fn handle(
    state: &AppState,
    tenant_id: TenantId,
    ticket_id: TicketId,
    message_id: TicketMessageId,
) -> AppResult<(&'static str, String)> {
    let cfg = settings(state, tenant_id).await?;
    if cfg.mode == BotMode::Off {
        return Ok(("failed", "the bot is off".into()));
    }
    let tenant = Tenant(Arc::new(state.billing.tenant(tenant_id).await?));
    let Some(t) = support::get_ticket(&state.pool, tenant_id, ticket_id).await? else {
        return Ok(("failed", "ticket not found".into()));
    };
    let Some((_, provider)) = state.billing.registry().ai(tenant_id).await? else {
        return Ok(("failed", "no AI integration is configured".into()));
    };
    if crate::state::check_rate(&state.limits.bot_daily, &tenant_id.to_string()).is_err() {
        return Ok(("failed", "daily limit reached".into()));
    }
    let origin = state.billing.tenant_url(tenant_id).await?;
    let origin = origin.trim_end_matches('/').to_owned();
    let to = recipient(state, &tenant, &t).await?;
    let locale = to.as_ref().map_or(tenant.default_locale, |(_, l)| *l);

    let messages = support::ticket_messages(&state.pool, tenant_id, t.id, false).await?;
    let asked = messages.iter().find(|m| m.id == message_id);
    // An e-mail whose sender could not be authenticated is never answered
    // automatically: the answer would go to the account's real address.
    // A guest's address is only what they typed: a person answers those.
    let verified_sender =
        t.client_id.is_some() && asked.is_some_and(|m| m.sender_verified != Some(false));
    // The answer goes to whoever wrote: no services for a sub-user who may
    // not see them.
    let sees_services = match (t.client_id, asked.and_then(|m| m.user_id).or(t.user_id)) {
        (Some(cid), Some(uid)) => {
            crate::routes::client::load_member_access(state, tenant_id, cid, uid)
                .await?
                .is_some_and(|a| a.allows("services"))
        }
        // By e-mail from the account's own address.
        (Some(_), None) => true,
        (None, _) => false,
    };
    let thread: Vec<TicketMessage> = messages
        .iter()
        .rev()
        .take(20)
        .rev()
        .map(|m| TicketMessage {
            author: if m.author_kind == AuthorKind::Staff {
                TicketAuthor::Staff
            } else {
                TicketAuthor::Customer
            },
            name: Some(m.author_name.clone()).filter(|n| !n.trim().is_empty()),
            body: ellipsis(&crate::markdown::plain_text(&m.body), 4000),
            sent_at: Some(m.created_at),
        })
        .collect();
    let last = asked.map(|m| m.body.clone()).unwrap_or_default();

    let mut kb = Vec::new();
    if !cfg.knowledge.trim().is_empty() {
        kb.push(KbSnippet {
            title: "Company notes and answering rules (follow these)".into(),
            url: format!("{origin}/contact"),
            content: ellipsis(cfg.knowledge.trim(), MAX_KNOWLEDGE),
        });
    }
    if let Some(cid) = t.client_id.filter(|_| sees_services) {
        let list = services::client_services(&state.pool, tenant_id, cid).await?;
        if !list.is_empty() {
            let lines: Vec<String> = list
                .iter()
                .take(25)
                .map(|s| {
                    format!(
                        "- {} | {} | status: {}{}",
                        s.product_name,
                        s.service.domain.clone().unwrap_or_default(),
                        s.service.status.as_str(),
                        s.service
                            .next_due_date
                            .map(|d| format!(" | next due: {d}"))
                            .unwrap_or_default()
                    )
                })
                .collect();
            kb.push(KbSnippet {
                title: "This customer's services".into(),
                url: format!("{origin}/client"),
                content: lines.join("\n"),
            });
        }
    }
    kb.extend(kb_snippets(state, &tenant, &origin, locale, &t.subject, &last).await?);

    let out = AiTasks::new(provider)
        .support_reply_draft(
            &thread,
            &kb,
            &SupportContext {
                company: tenant.display_name().to_owned(),
                subject: Some(t.subject.clone()),
                agent_name: Some(cfg.name.clone()),
                signature: None,
            },
            locale,
        )
        .await
        .map_err(|e| hos_core::CoreError::Validation(e.to_string()))?;
    let draft = out.value;

    let mut conn = state.pool.acquire().await?;
    if may_send(&cfg, &draft, verified_sender) {
        let body = if cfg.signature.trim().is_empty() {
            draft.reply.clone()
        } else {
            format!("{}\n\n{}", draft.reply, cfg.signature.trim())
        };
        let (_, updated) = support::reply_to_ticket(
            &mut conn,
            tenant_id,
            t.id,
            &NewTicketMessage {
                author_kind: AuthorKind::Staff,
                user_id: None,
                author_name: cfg.name.clone(),
                author_email: None,
                body: body.clone(),
                is_internal: false,
                source: MessageSource::Api,
                message_id: None,
                ip: None,
            },
        )
        .await?;
        drop(conn);
        let mut emailed = false;
        if let Some((to, locale)) = to {
            let url = if updated.client_id.is_some() {
                format!("{origin}/client/tickets/{}", updated.id)
            } else {
                format!("{origin}/contact")
            };
            let vars = json!({
                "user": {"name": to.name.clone().unwrap_or_default()},
                "ticket": {
                    "number": updated.number,
                    "subject": updated.subject,
                    "staff_name": cfg.name,
                    "reply_excerpt": ellipsis(&crate::markdown::plain_text(&body), 1200),
                    "url": url,
                },
            });
            let reply_to = crate::routes::webhooks::mail::reply_address_for(
                state, &tenant, &updated, &to.email,
            )
            .await?;
            emailed = mail::send_email_reply_to(
                state,
                &tenant,
                "ticket_reply",
                locale,
                &to,
                vars,
                reply_to,
            )
            .await
            .is_ok();
        }
        return Ok((
            "replied",
            format!(
                "model {} · e-mail {}",
                out.model,
                if emailed { "queued" } else { "not queued" }
            ),
        ));
    }

    let why = if cfg.mode == BotMode::Draft {
        "taslak kipi"
    } else if !verified_sender {
        "e-posta göndericisi doğrulanamadı"
    } else if draft.needs_human {
        "insan kararı gerekiyor"
    } else {
        "yeterince emin değil"
    };
    let note = format!(
        "**{} taslağı (müşteriye gönderilmedi: {why})**\n\n{}\n\n---\nGüven: {:?}{}",
        cfg.name,
        draft.reply,
        draft.confidence,
        if draft.internal_note.trim().is_empty() {
            String::new()
        } else {
            format!("\nNot: {}", draft.internal_note.trim())
        }
    );
    support::reply_to_ticket(
        &mut conn,
        tenant_id,
        t.id,
        &NewTicketMessage {
            author_kind: AuthorKind::Staff,
            user_id: None,
            author_name: cfg.name.clone(),
            author_email: None,
            body: note,
            is_internal: true,
            source: MessageSource::Api,
            message_id: None,
            ip: None,
        },
    )
    .await?;
    Ok(("drafted", format!("model {} · {why}", out.model)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(confidence: Level, needs_human: bool) -> SupportDraft {
        SupportDraft {
            reply: "x".into(),
            confidence,
            needs_human,
            used_kb_urls: vec![],
            internal_note: String::new(),
        }
    }

    #[test]
    fn the_bot_sends_only_when_it_is_sure() {
        let mut s = BotSettings {
            mode: BotMode::Auto,
            ..BotSettings::default()
        };
        assert!(may_send(&s, &draft(Level::High, false), true));
        assert!(!may_send(&s, &draft(Level::High, true), true));
        assert!(!may_send(&s, &draft(Level::Medium, false), true));
        assert!(!may_send(&s, &draft(Level::High, false), false));
        s.send_on_medium = true;
        assert!(may_send(&s, &draft(Level::Medium, false), true));
        assert!(!may_send(&s, &draft(Level::Low, false), true));
        s.mode = BotMode::Draft;
        assert!(!may_send(&s, &draft(Level::High, false), true));
    }
}
