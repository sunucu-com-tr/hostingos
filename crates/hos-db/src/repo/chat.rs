//! The website chat assistant's conversations (`chat_sessions`,
//! `chat_messages`; hos-web `visitor_chat`).

use std::net::IpAddr;

use chrono::{DateTime, Utc};
use hos_core::ids::TenantId;
use sqlx::{FromRow, PgExecutor};
use uuid::Uuid;

use crate::error::DbResult;

/// `chat_sessions` row.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ChatSessionRow {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub token_hash: String,
    pub locale: String,
    pub visitor_name: String,
    pub visitor_email: String,
    pub visitor_phone: String,
    pub first_page: String,
    pub ip: Option<IpAddr>,
    pub user_agent: String,
    pub visitor_messages: i32,
    pub wants_human: bool,
    pub pending_since: Option<DateTime<Utc>>,
    pub seen_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub last_message_at: DateTime<Utc>,
}

impl ChatSessionRow {
    /// The visitor left an e-mail address or a phone number.
    pub fn has_contact(&self) -> bool {
        !self.visitor_email.is_empty() || !self.visitor_phone.is_empty()
    }
}

/// `chat_messages` row.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ChatMessageRow {
    pub id: Uuid,
    pub session_id: Uuid,
    pub tenant_id: TenantId,
    /// `visitor` | `bot`.
    pub role: String,
    pub body: String,
    pub created_at: DateTime<Utc>,
}

/// Input of [`create_session`].
#[derive(Debug, Clone)]
pub struct NewChatSession<'a> {
    pub token_hash: &'a str,
    pub locale: &'a str,
    pub first_page: &'a str,
    pub ip: Option<IpAddr>,
    pub user_agent: &'a str,
}

/// Starts a conversation.
pub async fn create_session(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    new: &NewChatSession<'_>,
) -> DbResult<ChatSessionRow> {
    Ok(sqlx::query_as::<_, ChatSessionRow>(
        "insert into chat_sessions (id, tenant_id, token_hash, locale, first_page, ip, user_agent)
         values ($1, $2, $3, $4, left($5, 300), $6, left($7, 300)) returning *",
    )
    .bind(Uuid::now_v7())
    .bind(tenant_id)
    .bind(new.token_hash)
    .bind(new.locale)
    .bind(new.first_page)
    .bind(new.ip)
    .bind(new.user_agent)
    .fetch_one(db)
    .await?)
}

/// One conversation.
pub async fn get_session(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: Uuid,
) -> DbResult<Option<ChatSessionRow>> {
    Ok(sqlx::query_as::<_, ChatSessionRow>(
        "select * from chat_sessions where tenant_id = $1 and id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_optional(db)
    .await?)
}

/// The messages of a conversation, oldest first.
pub async fn messages(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    session_id: Uuid,
) -> DbResult<Vec<ChatMessageRow>> {
    Ok(sqlx::query_as::<_, ChatMessageRow>(
        "select * from chat_messages where tenant_id = $1 and session_id = $2
         order by created_at, id limit 400",
    )
    .bind(tenant_id)
    .bind(session_id)
    .fetch_all(db)
    .await?)
}

/// Adds the visitor's message and marks the conversation as waiting for an
/// answer. `false` (nothing stored) when an answer is already being
/// generated (`pending_since` younger than `stale_secs`).
pub async fn add_visitor_message(
    db: &mut sqlx::PgConnection,
    tenant_id: TenantId,
    session_id: Uuid,
    body: &str,
    stale_secs: i32,
) -> DbResult<bool> {
    let claimed = sqlx::query(
        "update chat_sessions
         set pending_since = now(), last_message_at = now(),
             visitor_messages = visitor_messages + 1, seen_at = null
         where tenant_id = $1 and id = $2
           and (pending_since is null or pending_since < now() - make_interval(secs => $3))",
    )
    .bind(tenant_id)
    .bind(session_id)
    .bind(f64::from(stale_secs))
    .execute(&mut *db)
    .await?
    .rows_affected()
        == 1;
    if claimed {
        insert_message(&mut *db, tenant_id, session_id, "visitor", body).await?;
    }
    Ok(claimed)
}

async fn insert_message(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    session_id: Uuid,
    role: &str,
    body: &str,
) -> DbResult<()> {
    sqlx::query(
        "insert into chat_messages (id, session_id, tenant_id, role, body)
         values ($1, $2, $3, $4, left($5, 8000))",
    )
    .bind(Uuid::now_v7())
    .bind(session_id)
    .bind(tenant_id)
    .bind(role)
    .bind(body)
    .execute(db)
    .await?;
    Ok(())
}

/// What the assistant learned in one answer.
#[derive(Debug, Clone, Default)]
pub struct BotAnswer<'a> {
    pub body: &'a str,
    /// Empty = unchanged.
    pub name: &'a str,
    pub email: &'a str,
    pub phone: &'a str,
    pub wants_human: bool,
}

/// Stores the assistant's answer, the contact details it found and ends the
/// wait.
pub async fn add_bot_answer(
    db: &mut sqlx::PgConnection,
    tenant_id: TenantId,
    session_id: Uuid,
    a: &BotAnswer<'_>,
) -> DbResult<()> {
    insert_message(&mut *db, tenant_id, session_id, "bot", a.body).await?;
    sqlx::query(
        "update chat_sessions
         set pending_since = null, last_message_at = now(),
             visitor_name = case when $3 <> '' then left($3, 120) else visitor_name end,
             visitor_email = case when $4 <> '' then left($4, 254) else visitor_email end,
             visitor_phone = case when $5 <> '' then left($5, 40) else visitor_phone end,
             wants_human = wants_human or $6
         where tenant_id = $1 and id = $2",
    )
    .bind(tenant_id)
    .bind(session_id)
    .bind(a.name)
    .bind(a.email)
    .bind(a.phone)
    .bind(a.wants_human)
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// Visitor messages of the company in the last 24 hours.
pub async fn visitor_messages_today(db: impl PgExecutor<'_>, tenant_id: TenantId) -> DbResult<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from chat_messages
         where tenant_id = $1 and role = 'visitor' and created_at > now() - interval '24 hours'",
    )
    .bind(tenant_id)
    .fetch_one(db)
    .await?)
}

/// A conversation in the staff list.
#[derive(Debug, Clone, PartialEq, Eq, FromRow)]
pub struct ChatListRow {
    #[sqlx(flatten)]
    pub session: ChatSessionRow,
    /// The visitor's first message.
    pub first_message: String,
    pub messages: i64,
}

/// Conversations, newest first. `leads_only`: those with contact details or
/// a request for a person.
pub async fn list_sessions(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    leads_only: bool,
    limit: i64,
) -> DbResult<Vec<ChatListRow>> {
    Ok(sqlx::query_as::<_, ChatListRow>(
        "select s.*,
                coalesce((select left(m.body, 200) from chat_messages m
                          where m.session_id = s.id and m.role = 'visitor'
                          order by m.created_at limit 1), '') as first_message,
                (select count(*) from chat_messages m where m.session_id = s.id) as messages
         from chat_sessions s
         where s.tenant_id = $1
           and (not $2 or s.wants_human or s.visitor_email <> '' or s.visitor_phone <> '')
         order by s.last_message_at desc
         limit $3",
    )
    .bind(tenant_id)
    .bind(leads_only)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// Conversations with contact details or a request for a person that no
/// staff member has opened yet.
pub async fn unseen_leads(db: impl PgExecutor<'_>, tenant_id: TenantId) -> DbResult<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from chat_sessions
         where tenant_id = $1 and seen_at is null
           and (wants_human or visitor_email <> '' or visitor_phone <> '')",
    )
    .bind(tenant_id)
    .fetch_one(db)
    .await?)
}

/// Marks a conversation as read by the staff.
pub async fn mark_seen(db: impl PgExecutor<'_>, tenant_id: TenantId, id: Uuid) -> DbResult<()> {
    sqlx::query("update chat_sessions set seen_at = now() where tenant_id = $1 and id = $2 and seen_at is null")
        .bind(tenant_id)
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// Deletes a conversation with its messages; `false` when there is none.
pub async fn delete_session(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: Uuid,
) -> DbResult<bool> {
    Ok(
        sqlx::query("delete from chat_sessions where tenant_id = $1 and id = $2")
            .bind(tenant_id)
            .bind(id)
            .execute(db)
            .await?
            .rows_affected()
            == 1,
    )
}

/// Deletes, in every company, the conversations whose last message is older
/// than the company's `chat.widget` → `retention_days` (180 when not set;
/// 0 = kept). Returns how many.
pub async fn prune_expired(db: impl PgExecutor<'_>) -> DbResult<u64> {
    Ok(sqlx::query(
        "delete from chat_sessions c
         using tenants t
         left join tenant_settings s on s.tenant_id = t.id and s.key = 'chat.widget'
         where c.tenant_id = t.id
           and coalesce((s.value->>'retention_days')::int, 180) > 0
           and c.last_message_at < now() - make_interval(
                 days => coalesce((s.value->>'retention_days')::int, 180))",
    )
    .execute(db)
    .await?
    .rows_affected())
}
