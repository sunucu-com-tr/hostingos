//! E-mail to many clients (`mailings`; migration 0067). The messages are
//! `email_log` rows related to the mailing; [`report`] counts them.

use chrono::{DateTime, Utc};
use hos_core::domain::Locale;
use hos_core::ids::{ClientGroupId, ClientId, ProductId, TenantId, UserId};
use hos_core::string_enum;
use sqlx::{FromRow, PgExecutor};
use uuid::Uuid;

use crate::error::DbResult;

/// `email_log.related_type` of the messages of a mailing.
pub const RELATED: &str = "mailing";

hos_core::define_id! {
    /// `mailings`.
    pub struct MailingId;
}

string_enum! {
    /// What a mailing is about; decides who may get it.
    pub enum MailingKind {
        /// About the service: every chosen client.
        Notice => "notice",
        /// Marketing: only clients who opted in.
        Campaign => "campaign",
    }
}

string_enum! {
    /// Which clients a mailing goes to (active accounts only).
    pub enum MailingAudience {
        /// Every active client.
        All => "all",
        /// Clients with a live service of one of the products.
        Products => "products",
        /// Members of a client group.
        Group => "group",
    }
}

/// `mailings` row.
#[derive(Debug, Clone, FromRow)]
pub struct MailingRow {
    pub id: MailingId,
    pub tenant_id: TenantId,
    pub kind: MailingKind,
    pub subject: String,
    pub body: String,
    pub audience: MailingAudience,
    pub product_ids: Vec<Uuid>,
    pub group_id: Option<ClientGroupId>,
    pub status: String,
    pub recipient_count: i32,
    pub created_by: Option<UserId>,
    pub sent_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl MailingRow {
    /// Not sent yet: may be edited, deleted and sent.
    pub fn is_draft(&self) -> bool {
        self.status == "draft"
    }
}

/// Fields of a draft.
#[derive(Debug, Clone)]
pub struct MailingInput {
    pub kind: MailingKind,
    pub subject: String,
    pub body: String,
    pub audience: MailingAudience,
    pub product_ids: Vec<ProductId>,
    pub group_id: Option<ClientGroupId>,
}

/// One recipient: an address gets a mailing once, whatever the number of
/// accounts using it.
#[derive(Debug, Clone, FromRow)]
pub struct Recipient {
    pub client_id: ClientId,
    pub email: String,
    pub locale: Locale,
    pub unsubscribe_token: Uuid,
}

/// Delivery counts of a sent mailing.
#[derive(Debug, Clone, Copy, Default, FromRow)]
pub struct MailingReport {
    pub queued: i64,
    pub sent: i64,
    pub failed: i64,
}

/// Address of the unsubscribe page; `base` is the site's origin.
pub fn unsubscribe_url(base: &str, token: Uuid) -> String {
    format!("{}/unsubscribe/{token}", base.trim_end_matches('/'))
}

fn uuids(ids: &[ProductId]) -> Vec<Uuid> {
    ids.iter().map(|p| p.into_uuid()).collect()
}

/// Newest first.
pub async fn list(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    limit: i64,
) -> DbResult<Vec<MailingRow>> {
    Ok(sqlx::query_as(
        "select * from mailings where tenant_id = $1 order by created_at desc, id desc limit $2",
    )
    .bind(tenant_id)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// One mailing.
pub async fn get(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: MailingId,
) -> DbResult<Option<MailingRow>> {
    Ok(
        sqlx::query_as("select * from mailings where tenant_id = $1 and id = $2")
            .bind(tenant_id)
            .bind(id)
            .fetch_optional(db)
            .await?,
    )
}

/// Creates a draft.
pub async fn create(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    by: UserId,
    m: &MailingInput,
) -> DbResult<MailingId> {
    let id = MailingId::new();
    sqlx::query(
        "insert into mailings (id, tenant_id, kind, subject, body, audience, product_ids, group_id, created_by)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(m.kind)
    .bind(&m.subject)
    .bind(&m.body)
    .bind(m.audience)
    .bind(uuids(&m.product_ids))
    .bind(m.group_id)
    .bind(by)
    .execute(db)
    .await?;
    Ok(id)
}

/// Changes a draft; `false` when it was sent meanwhile.
pub async fn update(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: MailingId,
    m: &MailingInput,
) -> DbResult<bool> {
    let res = sqlx::query(
        "update mailings set kind = $3, subject = $4, body = $5, audience = $6, product_ids = $7, group_id = $8
         where tenant_id = $1 and id = $2 and status = 'draft'",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(m.kind)
    .bind(&m.subject)
    .bind(&m.body)
    .bind(m.audience)
    .bind(uuids(&m.product_ids))
    .bind(m.group_id)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Deletes a draft; a sent mailing stays as the record of what went out.
pub async fn delete(db: impl PgExecutor<'_>, tenant_id: TenantId, id: MailingId) -> DbResult<bool> {
    let res =
        sqlx::query("delete from mailings where tenant_id = $1 and id = $2 and status = 'draft'")
            .bind(tenant_id)
            .bind(id)
            .execute(db)
            .await?;
    Ok(res.rows_affected() == 1)
}

/// Takes the draft for sending. `None` when it was already sent: of two
/// simultaneous requests only one gets the row.
pub async fn claim(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: MailingId,
    now: DateTime<Utc>,
) -> DbResult<Option<MailingRow>> {
    Ok(sqlx::query_as(
        "update mailings set status = 'sent', sent_at = $3
         where tenant_id = $1 and id = $2 and status = 'draft' returning *",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(now)
    .fetch_optional(db)
    .await?)
}

/// Records how many messages were queued.
pub async fn set_recipient_count(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: MailingId,
    n: i32,
) -> DbResult<()> {
    sqlx::query("update mailings set recipient_count = $3 where tenant_id = $1 and id = $2")
        .bind(tenant_id)
        .bind(id)
        .bind(n)
        .execute(db)
        .await?;
    Ok(())
}

/// Who gets the mailing now, one row per address.
pub async fn recipients(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    m: &MailingRow,
) -> DbResult<Vec<Recipient>> {
    Ok(sqlx::query_as(
        "select distinct on (lower(c.email::text))
                c.id as client_id, c.email::text as email, c.locale, c.unsubscribe_token
         from clients c
         where c.tenant_id = $1 and c.status = 'active'
           and ($2 <> 'campaign' or c.marketing_opt_in)
           and case $3
                 when 'all' then true
                 when 'group' then coalesce(c.group_id = $4, false)
                 else exists (select 1 from services s
                              where s.tenant_id = c.tenant_id and s.client_id = c.id
                                and s.status in ('active', 'suspended')
                                and s.product_id = any($5))
               end
         order by lower(c.email::text), c.created_at, c.id",
    )
    .bind(tenant_id)
    .bind(m.kind.as_str())
    .bind(m.audience.as_str())
    .bind(m.group_id)
    .bind(&m.product_ids)
    .fetch_all(db)
    .await?)
}

/// Delivery counts.
pub async fn report(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: MailingId,
) -> DbResult<MailingReport> {
    Ok(sqlx::query_as(
        "select count(*) filter (where status = 'queued') as queued,
                count(*) filter (where status = 'sent') as sent,
                count(*) filter (where status not in ('queued', 'sent')) as failed
         from email_log where tenant_id = $1 and related_type = 'mailing' and related_id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_one(db)
    .await?)
}

/// Addresses that did not get it, with the reason.
pub async fn failures(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: MailingId,
) -> DbResult<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "select to_address::text, coalesce(error, '') from email_log
         where tenant_id = $1 and related_type = 'mailing' and related_id = $2
           and status not in ('queued', 'sent')
         order by to_address limit 200",
    )
    .bind(tenant_id)
    .bind(id)
    .fetch_all(db)
    .await?)
}

/// The unsubscribe token for a logged message, when it belongs to a campaign.
pub async fn campaign_token(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: MailingId,
    client_id: ClientId,
) -> DbResult<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "select c.unsubscribe_token from mailings m
         join clients c on c.tenant_id = m.tenant_id and c.id = $3
         where m.tenant_id = $1 and m.id = $2 and m.kind = 'campaign'",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(client_id)
    .fetch_optional(db)
    .await?)
}

/// Whether an unsubscribe link belongs to a client.
pub async fn token_exists(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    token: Uuid,
) -> DbResult<bool> {
    Ok(sqlx::query_scalar(
        "select exists (select 1 from clients where tenant_id = $1 and unsubscribe_token = $2)",
    )
    .bind(tenant_id)
    .bind(token)
    .fetch_one(db)
    .await?)
}

/// No more campaigns to the address behind `token` (every account using it).
pub async fn unsubscribe(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    token: Uuid,
) -> DbResult<bool> {
    let res = sqlx::query(
        "update clients c set marketing_opt_in = false
         from clients t
         where t.tenant_id = $1 and t.unsubscribe_token = $2
           and c.tenant_id = t.tenant_id and c.email = t.email",
    )
    .bind(tenant_id)
    .bind(token)
    .execute(db)
    .await?;
    Ok(res.rows_affected() > 0)
}
