//! Agreements signed electronically in the client area (`agreements`,
//! `agreement_versions`, `agreement_signatures`, migration 0059).
//!
//! The document is edited as a draft; publishing copies it into an immutable
//! version. Clients sign a version; a signature stores the hash of the text
//! it was given for.

use std::net::IpAddr;

use chrono::{DateTime, Utc};
use hos_core::ids::{ClientId, TenantId, UserId};
use sqlx::{FromRow, PgConnection, PgExecutor};
use uuid::Uuid;

use crate::error::DbResult;

/// `agreements` row.
#[derive(Debug, Clone, FromRow)]
pub struct AgreementRow {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub slug: String,
    pub title: String,
    pub summary: Option<String>,
    pub body: String,
    pub status: String,
    pub requires_signature: bool,
    pub sort_order: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// `agreement_versions` row.
#[derive(Debug, Clone, FromRow)]
pub struct VersionRow {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub agreement_id: Uuid,
    pub version: i32,
    pub title: String,
    pub body: String,
    pub body_sha256: String,
    pub published_at: DateTime<Utc>,
    pub published_by: Option<UserId>,
    pub company_signed_at: Option<DateTime<Utc>>,
    pub company_signer_id: Option<UserId>,
    pub company_signer_name: Option<String>,
    pub company_signer_title: Option<String>,
    pub company_signer_ip: Option<IpAddr>,
}

/// `agreement_signatures` row.
#[derive(Debug, Clone, FromRow)]
pub struct SignatureRow {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub version_id: Uuid,
    pub client_id: ClientId,
    pub user_id: Option<UserId>,
    pub signer_name: String,
    pub signer_title: Option<String>,
    pub signer_company: Option<String>,
    pub signer_email: Option<String>,
    pub ip: Option<IpAddr>,
    pub user_agent: Option<String>,
    pub body_sha256: String,
    pub signed_at: DateTime<Utc>,
}

/// A signature with what the admin list shows next to it.
#[derive(Debug, Clone, FromRow)]
pub struct SignatureListRow {
    #[sqlx(flatten)]
    pub signature: SignatureRow,
    pub version: i32,
    pub client_name: String,
}

/// An agreement in the admin list.
#[derive(Debug, Clone, FromRow)]
pub struct AgreementListRow {
    #[sqlx(flatten)]
    pub agreement: AgreementRow,
    /// Newest published version number.
    pub version: Option<i32>,
    /// Clients who signed the newest version.
    pub signed: i64,
}

/// Editable fields of an agreement.
#[derive(Debug, Clone)]
pub struct AgreementInput {
    pub slug: String,
    pub title: String,
    pub summary: Option<String>,
    pub body: String,
    pub requires_signature: bool,
    pub sort_order: i32,
}

/// Every agreement with its newest version and signature count.
pub async fn list(db: impl PgExecutor<'_>, tenant_id: TenantId) -> DbResult<Vec<AgreementListRow>> {
    Ok(sqlx::query_as(
        "select a.*, v.version,
                (select count(*) from agreement_signatures s where s.version_id = v.id) as signed
         from agreements a
         left join lateral (
             select id, version from agreement_versions
             where agreement_id = a.id order by version desc limit 1
         ) v on true
         where a.tenant_id = $1
         order by a.sort_order, a.title",
    )
    .bind(tenant_id)
    .fetch_all(db)
    .await?)
}

/// One agreement.
pub async fn get(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: Uuid,
) -> DbResult<Option<AgreementRow>> {
    Ok(
        sqlx::query_as("select * from agreements where tenant_id = $1 and id = $2")
            .bind(tenant_id)
            .bind(id)
            .fetch_optional(db)
            .await?,
    )
}

/// A published agreement by slug.
pub async fn published_by_slug(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    slug: &str,
) -> DbResult<Option<AgreementRow>> {
    Ok(sqlx::query_as(
        "select * from agreements where tenant_id = $1 and slug = $2 and status = 'published'",
    )
    .bind(tenant_id)
    .bind(slug)
    .fetch_optional(db)
    .await?)
}

/// Creates a draft. `None`: the slug is taken.
pub async fn create(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    a: &AgreementInput,
) -> DbResult<Option<AgreementRow>> {
    Ok(sqlx::query_as(
        "insert into agreements (tenant_id, slug, title, summary, body, requires_signature, sort_order)
         values ($1, $2, $3, $4, $5, $6, $7)
         on conflict (tenant_id, slug) do nothing
         returning *",
    )
    .bind(tenant_id)
    .bind(&a.slug)
    .bind(&a.title)
    .bind(&a.summary)
    .bind(&a.body)
    .bind(a.requires_signature)
    .bind(a.sort_order)
    .fetch_optional(db)
    .await?)
}

/// Saves the draft text and settings (the slug stays).
pub async fn update(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: Uuid,
    a: &AgreementInput,
) -> DbResult<bool> {
    let res = sqlx::query(
        "update agreements set title = $3, summary = $4, body = $5, requires_signature = $6,
                sort_order = $7, updated_at = now()
         where tenant_id = $1 and id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(&a.title)
    .bind(&a.summary)
    .bind(&a.body)
    .bind(a.requires_signature)
    .bind(a.sort_order)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Sets the status (`draft`, `published`, `archived`).
pub async fn set_status(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: Uuid,
    status: &str,
) -> DbResult<bool> {
    let res = sqlx::query(
        "update agreements set status = $3, updated_at = now() where tenant_id = $1 and id = $2",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(status)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Deletes an agreement that was never published.
pub async fn delete_unpublished(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: Uuid,
) -> DbResult<bool> {
    let res = sqlx::query(
        "delete from agreements a where a.tenant_id = $1 and a.id = $2
           and not exists (select 1 from agreement_versions v where v.agreement_id = a.id)",
    )
    .bind(tenant_id)
    .bind(id)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Copies the draft into a new version and marks the agreement published.
/// `sha256` is the hash of the draft body. `None`: the agreement is gone.
pub async fn publish(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    id: Uuid,
    sha256: &str,
    by: Option<UserId>,
) -> DbResult<Option<VersionRow>> {
    let mut tx = sqlx::Connection::begin(conn).await?;
    let Some(a): Option<AgreementRow> =
        sqlx::query_as("select * from agreements where tenant_id = $1 and id = $2 for update")
            .bind(tenant_id)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
    else {
        return Ok(None);
    };
    let row: VersionRow = sqlx::query_as(
        "insert into agreement_versions (tenant_id, agreement_id, version, title, body, body_sha256, published_by)
         values ($1, $2, coalesce((select max(version) from agreement_versions where agreement_id = $2), 0) + 1,
                 $3, $4, $5, $6)
         returning *",
    )
    .bind(tenant_id)
    .bind(id)
    .bind(&a.title)
    .bind(&a.body)
    .bind(sha256)
    .bind(by)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query("update agreements set status = 'published', updated_at = now() where id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(row))
}

/// Versions of an agreement, newest first.
pub async fn versions(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    agreement_id: Uuid,
) -> DbResult<Vec<VersionRow>> {
    Ok(sqlx::query_as(
        "select * from agreement_versions where tenant_id = $1 and agreement_id = $2
         order by version desc",
    )
    .bind(tenant_id)
    .bind(agreement_id)
    .fetch_all(db)
    .await?)
}

/// Newest version of an agreement.
pub async fn latest_version(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    agreement_id: Uuid,
) -> DbResult<Option<VersionRow>> {
    Ok(sqlx::query_as(
        "select * from agreement_versions where tenant_id = $1 and agreement_id = $2
         order by version desc limit 1",
    )
    .bind(tenant_id)
    .bind(agreement_id)
    .fetch_optional(db)
    .await?)
}

/// One version.
pub async fn version(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: Uuid,
) -> DbResult<Option<VersionRow>> {
    Ok(
        sqlx::query_as("select * from agreement_versions where tenant_id = $1 and id = $2")
            .bind(tenant_id)
            .bind(id)
            .fetch_optional(db)
            .await?,
    )
}

/// Records the company's signature on a version that has none yet.
pub async fn sign_for_company(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    version_id: Uuid,
    by: UserId,
    name: &str,
    title: Option<&str>,
    ip: Option<IpAddr>,
) -> DbResult<bool> {
    let res = sqlx::query(
        "update agreement_versions set company_signed_at = now(), company_signer_id = $3,
                company_signer_name = $4, company_signer_title = $5, company_signer_ip = $6
         where tenant_id = $1 and id = $2 and company_signed_at is null",
    )
    .bind(tenant_id)
    .bind(version_id)
    .bind(by)
    .bind(name)
    .bind(title)
    .bind(ip)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// A client's signature.
#[derive(Debug, Clone)]
pub struct NewSignature<'a> {
    pub version_id: Uuid,
    pub client_id: ClientId,
    pub user_id: Option<UserId>,
    pub name: &'a str,
    pub title: Option<&'a str>,
    pub company: Option<&'a str>,
    pub email: Option<&'a str>,
    pub ip: Option<IpAddr>,
    pub user_agent: Option<&'a str>,
    pub body_sha256: &'a str,
}

/// Stores a client's signature. `None`: the client signed this version
/// already.
pub async fn sign(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    s: &NewSignature<'_>,
) -> DbResult<Option<SignatureRow>> {
    Ok(sqlx::query_as(
        "insert into agreement_signatures
             (tenant_id, version_id, client_id, user_id, signer_name, signer_title, signer_company,
              signer_email, ip, user_agent, body_sha256)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         on conflict (version_id, client_id) do nothing
         returning *",
    )
    .bind(tenant_id)
    .bind(s.version_id)
    .bind(s.client_id)
    .bind(s.user_id)
    .bind(s.name)
    .bind(s.title)
    .bind(s.company)
    .bind(s.email)
    .bind(s.ip)
    .bind(s.user_agent)
    .bind(s.body_sha256)
    .fetch_optional(db)
    .await?)
}

/// A client's signature of a version.
pub async fn signature(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    version_id: Uuid,
    client_id: ClientId,
) -> DbResult<Option<SignatureRow>> {
    Ok(sqlx::query_as(
        "select * from agreement_signatures
         where tenant_id = $1 and version_id = $2 and client_id = $3",
    )
    .bind(tenant_id)
    .bind(version_id)
    .bind(client_id)
    .fetch_optional(db)
    .await?)
}

/// One signature by id.
pub async fn signature_by_id(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    id: Uuid,
) -> DbResult<Option<SignatureRow>> {
    Ok(
        sqlx::query_as("select * from agreement_signatures where tenant_id = $1 and id = $2")
            .bind(tenant_id)
            .bind(id)
            .fetch_optional(db)
            .await?,
    )
}

/// Signatures of an agreement (every version), newest first.
pub async fn signatures(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    agreement_id: Uuid,
    limit: i64,
) -> DbResult<Vec<SignatureListRow>> {
    Ok(sqlx::query_as(
        "select s.*, v.version,
                coalesce(nullif(c.company_name, ''), nullif(trim(c.first_name || ' ' || c.last_name), ''), c.email) as client_name
         from agreement_signatures s
         join agreement_versions v on v.id = s.version_id
         join clients c on c.tenant_id = s.tenant_id and c.id = s.client_id
         where s.tenant_id = $1 and v.agreement_id = $2
         order by s.signed_at desc limit $3",
    )
    .bind(tenant_id)
    .bind(agreement_id)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// What a client sees of one agreement.
#[derive(Debug, Clone)]
pub struct ClientAgreement {
    pub agreement: AgreementRow,
    /// Newest published version.
    pub latest: VersionRow,
    /// The client's signature of the newest version.
    pub signature: Option<SignatureRow>,
    /// Version number of an older signature, when the newest is unsigned.
    pub signed_older: Option<i32>,
}

/// Published agreements with the client's signing state.
pub async fn for_client(
    conn: &mut PgConnection,
    tenant_id: TenantId,
    client_id: ClientId,
) -> DbResult<Vec<ClientAgreement>> {
    let agreements: Vec<AgreementRow> = sqlx::query_as(
        "select * from agreements where tenant_id = $1 and status = 'published'
         order by sort_order, title",
    )
    .bind(tenant_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(agreements.len());
    for agreement in agreements {
        let Some(latest) = latest_version(&mut *conn, tenant_id, agreement.id).await? else {
            continue;
        };
        let sig = signature(&mut *conn, tenant_id, latest.id, client_id).await?;
        let signed_older = if sig.is_some() {
            None
        } else {
            sqlx::query_scalar(
                "select max(v.version) from agreement_signatures s
                 join agreement_versions v on v.id = s.version_id
                 where s.tenant_id = $1 and s.client_id = $2 and v.agreement_id = $3",
            )
            .bind(tenant_id)
            .bind(client_id)
            .bind(agreement.id)
            .fetch_one(&mut *conn)
            .await?
        };
        out.push(ClientAgreement {
            agreement,
            latest,
            signature: sig,
            signed_older,
        });
    }
    Ok(out)
}

/// Number of published agreements the client still has to sign.
pub async fn pending_count(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    client_id: ClientId,
) -> DbResult<i64> {
    Ok(sqlx::query_scalar(
        "select count(*) from agreements a
         join lateral (
             select id from agreement_versions where agreement_id = a.id order by version desc limit 1
         ) v on true
         where a.tenant_id = $1 and a.status = 'published' and a.requires_signature
           and not exists (
               select 1 from agreement_signatures s where s.version_id = v.id and s.client_id = $2
           )",
    )
    .bind(tenant_id)
    .bind(client_id)
    .fetch_one(db)
    .await?)
}

/// Legal name of the company (its display name when none is set).
pub async fn company_name(db: impl PgExecutor<'_>, tenant_id: TenantId) -> DbResult<String> {
    Ok(sqlx::query_scalar(
        "select coalesce(nullif(trim(legal_name), ''), name) from tenants where id = $1",
    )
    .bind(tenant_id)
    .fetch_optional(db)
    .await?
    .unwrap_or_default())
}
