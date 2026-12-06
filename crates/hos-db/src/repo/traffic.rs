//! Visitor traffic (`traffic_events`) and Search Console statistics
//! (`search_query_stats`); migration 0057.
//!
//! Definitions shared by every query here:
//!
//! * a **view** is one row;
//! * a **visit** is a row with `entry = true` (the first view of a browser
//!   tab session);
//! * a **visitor** is a distinct `(day, visitor)` pair: the visitor hash
//!   changes every day, so visitors of a range are the sum of the daily
//!   unique visitors.

use chrono::{DateTime, NaiveDate, Utc};
use hos_core::ids::TenantId;
use serde::Serialize;
use sqlx::{FromRow, PgExecutor};

use crate::error::DbResult;

/// One page view to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEvent<'a> {
    pub day: NaiveDate,
    pub visitor: &'a str,
    pub entry: bool,
    pub path: &'a str,
    pub locale: &'a str,
    pub channel: &'a str,
    pub source: &'a str,
    pub medium: &'a str,
    pub campaign: &'a str,
    pub device: &'a str,
    pub browser: &'a str,
    pub os: &'a str,
    pub country: &'a str,
}

/// Stores one page view.
pub async fn insert_event(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    e: &NewEvent<'_>,
) -> DbResult<()> {
    sqlx::query(
        "insert into traffic_events
           (tenant_id, day, visitor, entry, path, locale, channel, source, medium, campaign,
            device, browser, os, country)
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(tenant_id)
    .bind(e.day)
    .bind(e.visitor)
    .bind(e.entry)
    .bind(e.path)
    .bind(e.locale)
    .bind(e.channel)
    .bind(e.source)
    .bind(e.medium)
    .bind(e.campaign)
    .bind(e.device)
    .bind(e.browser)
    .bind(e.os)
    .bind(e.country)
    .execute(db)
    .await?;
    Ok(())
}

/// Views, visits and visitors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, FromRow)]
pub struct Totals {
    pub views: i64,
    pub visits: i64,
    pub visitors: i64,
}

/// Totals of `[from, to]` (company-local days, inclusive).
pub async fn totals(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    from: NaiveDate,
    to: NaiveDate,
) -> DbResult<Totals> {
    Ok(sqlx::query_as::<_, Totals>(
        "select count(*)::bigint as views,
                count(*) filter (where entry)::bigint as visits,
                count(distinct (day, visitor))::bigint as visitors
         from traffic_events where tenant_id = $1 and day between $2 and $3",
    )
    .bind(tenant_id)
    .bind(from)
    .bind(to)
    .fetch_one(db)
    .await?)
}

/// Totals of one day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, FromRow)]
pub struct DayRow {
    pub day: NaiveDate,
    pub views: i64,
    pub visits: i64,
    pub visitors: i64,
}

/// One row per day of `[from, to]` (days without traffic included, as zeros).
pub async fn daily(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    from: NaiveDate,
    to: NaiveDate,
) -> DbResult<Vec<DayRow>> {
    Ok(sqlx::query_as::<_, DayRow>(
        "select d::date as day,
                count(e.id)::bigint as views,
                count(e.id) filter (where e.entry)::bigint as visits,
                count(distinct e.visitor)::bigint as visitors
         from generate_series($2::date, $3::date, interval '1 day') d
         left join traffic_events e on e.tenant_id = $1 and e.day = d::date
         group by d order by d",
    )
    .bind(tenant_id)
    .bind(from)
    .bind(to)
    .fetch_all(db)
    .await?)
}

/// What [`breakdown`] groups by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dimension {
    /// Viewed page.
    Page,
    /// First page of a visit.
    Landing,
    /// Acquisition channel.
    Channel,
    /// Referring site / search engine / `utm_source` (with its channel).
    Source,
    /// `utm_campaign`.
    Campaign,
    Device,
    Browser,
    Os,
    Country,
    /// Page language.
    Locale,
}

impl Dimension {
    /// `(key expression, extra expression, where clause)`. Fixed SQL only:
    /// nothing here comes from a request.
    fn sql(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Page => ("path", "''", "true"),
            Self::Landing => ("path", "''", "entry"),
            Self::Channel => ("channel", "''", "true"),
            Self::Source => ("source", "channel", "source <> ''"),
            Self::Campaign => ("campaign", "source", "campaign <> ''"),
            Self::Device => ("device", "''", "true"),
            Self::Browser => ("browser", "''", "browser <> ''"),
            Self::Os => ("os", "''", "os <> ''"),
            Self::Country => ("country", "''", "country <> ''"),
            Self::Locale => ("locale", "''", "locale <> ''"),
        }
    }
}

/// One group of a [`breakdown`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, FromRow)]
pub struct DimRow {
    /// Group value (a path, a channel, a host …).
    pub key: String,
    /// Second column of the dimension (the channel of a source, the source
    /// of a campaign), otherwise empty.
    pub extra: String,
    pub views: i64,
    pub visits: i64,
    pub visitors: i64,
}

/// Traffic of `[from, to]` grouped by `dim`, busiest first.
pub async fn breakdown(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    from: NaiveDate,
    to: NaiveDate,
    dim: Dimension,
    limit: i64,
) -> DbResult<Vec<DimRow>> {
    let (key, extra, filter) = dim.sql();
    let sql = format!(
        "select {key} as key, {extra} as extra,
                count(*)::bigint as views,
                count(*) filter (where entry)::bigint as visits,
                count(distinct (day, visitor))::bigint as visitors
         from traffic_events
         where tenant_id = $1 and day between $2 and $3 and {filter}
         group by 1, 2
         order by visitors desc, views desc, key
         limit $4"
    );
    Ok(sqlx::query_as::<_, DimRow>(&sql)
        .bind(tenant_id)
        .bind(from)
        .bind(to)
        .bind(limit.clamp(1, 5000))
        .fetch_all(db)
        .await?)
}

/// A visitor seen in the last minutes: the latest page view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, FromRow)]
pub struct LiveVisitor {
    pub path: String,
    pub channel: String,
    pub source: String,
    pub device: String,
    /// Page views of the visitor in the window.
    pub views: i64,
    pub last_at: DateTime<Utc>,
}

/// Visitors with a page view in the last `minutes`, latest first.
pub async fn live(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    minutes: i32,
    limit: i64,
) -> DbResult<Vec<LiveVisitor>> {
    Ok(sqlx::query_as::<_, LiveVisitor>(
        "select path, channel, source, device, views, last_at from (
           select distinct on (visitor) path, channel, source, device,
                  count(*) over (partition by visitor)::bigint as views,
                  occurred_at as last_at
           from traffic_events
           where tenant_id = $1 and occurred_at > now() - make_interval(mins => $2)
           order by visitor, occurred_at desc
         ) v order by last_at desc limit $3",
    )
    .bind(tenant_id)
    .bind(minutes.clamp(1, 1440))
    .bind(limit.clamp(1, 500))
    .fetch_all(db)
    .await?)
}

/// Counts one fetch of `path` by a named crawler.
pub async fn record_crawler(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    day: NaiveDate,
    crawler: &str,
    kind: &str,
    path: &str,
) -> DbResult<()> {
    sqlx::query(
        "insert into traffic_crawler_hits (tenant_id, day, crawler, kind, path, hits)
         values ($1, $2, $3, $4, $5, 1)
         on conflict (tenant_id, day, crawler, path)
         do update set hits = traffic_crawler_hits.hits + 1, last_at = now()",
    )
    .bind(tenant_id)
    .bind(day)
    .bind(crawler)
    .bind(kind)
    .bind(path)
    .execute(db)
    .await?;
    Ok(())
}

/// A crawler's activity in a range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, FromRow)]
pub struct CrawlerRow {
    pub crawler: String,
    /// `search`, `ai` or `other`.
    pub kind: String,
    pub hits: i64,
    /// Distinct addresses fetched.
    pub pages: i64,
    pub last_at: DateTime<Utc>,
}

/// Crawlers of `[from, to]`, busiest first.
pub async fn crawlers(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    from: NaiveDate,
    to: NaiveDate,
) -> DbResult<Vec<CrawlerRow>> {
    Ok(sqlx::query_as::<_, CrawlerRow>(
        "select crawler, min(kind) as kind, sum(hits)::bigint as hits,
                count(distinct path)::bigint as pages, max(last_at) as last_at
         from traffic_crawler_hits
         where tenant_id = $1 and day between $2 and $3
         group by crawler order by hits desc, crawler",
    )
    .bind(tenant_id)
    .bind(from)
    .bind(to)
    .fetch_all(db)
    .await?)
}

/// An address fetched by crawlers of one kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, FromRow)]
pub struct CrawlerPage {
    pub path: String,
    pub hits: i64,
    /// Names of the crawlers, comma separated.
    pub crawlers: String,
}

/// Addresses fetched by crawlers of `kind` in `[from, to]`, busiest first.
pub async fn crawler_pages(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    from: NaiveDate,
    to: NaiveDate,
    kind: &str,
    limit: i64,
) -> DbResult<Vec<CrawlerPage>> {
    Ok(sqlx::query_as::<_, CrawlerPage>(
        "select path, sum(hits)::bigint as hits,
                string_agg(distinct crawler, ', ' order by crawler) as crawlers
         from traffic_crawler_hits
         where tenant_id = $1 and day between $2 and $3 and kind = $4
         group by path order by hits desc, path limit $5",
    )
    .bind(tenant_id)
    .bind(from)
    .bind(to)
    .bind(kind)
    .bind(limit.clamp(1, 5000))
    .fetch_all(db)
    .await?)
}

/// Crawler fetches per day of `[from, to]` for one kind (days without any
/// are left out).
pub async fn crawler_daily(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    from: NaiveDate,
    to: NaiveDate,
    kind: &str,
) -> DbResult<Vec<(NaiveDate, i64)>> {
    Ok(sqlx::query_as(
        "select day, sum(hits)::bigint from traffic_crawler_hits
         where tenant_id = $1 and day between $2 and $3 and kind = $4
         group by day order by day",
    )
    .bind(tenant_id)
    .bind(from)
    .bind(to)
    .bind(kind)
    .fetch_all(db)
    .await?)
}

/// Deletes crawler counts older than `keep_days` (all companies).
pub async fn purge_crawler_hits(db: impl PgExecutor<'_>, keep_days: i32) -> DbResult<u64> {
    Ok(
        sqlx::query("delete from traffic_crawler_hits where day < current_date - $1::int")
            .bind(keep_days.max(1))
            .execute(db)
            .await?
            .rows_affected(),
    )
}

/// Deletes every crawler count of a company.
pub async fn delete_crawler_hits(db: impl PgExecutor<'_>, tenant_id: TenantId) -> DbResult<u64> {
    Ok(
        sqlx::query("delete from traffic_crawler_hits where tenant_id = $1")
            .bind(tenant_id)
            .execute(db)
            .await?
            .rows_affected(),
    )
}

/// Stored page views of a company.
pub async fn stored_views(db: impl PgExecutor<'_>, tenant_id: TenantId) -> DbResult<i64> {
    Ok(
        sqlx::query_scalar("select count(*)::bigint from traffic_events where tenant_id = $1")
            .bind(tenant_id)
            .fetch_one(db)
            .await?,
    )
}

/// Deletes page views older than `keep_days` (all companies).
pub async fn purge_events(db: impl PgExecutor<'_>, keep_days: i32) -> DbResult<u64> {
    Ok(
        sqlx::query("delete from traffic_events where day < current_date - $1::int")
            .bind(keep_days.max(1))
            .execute(db)
            .await?
            .rows_affected(),
    )
}

/// Deletes every page view of a company (the "delete data" button).
pub async fn delete_events(db: impl PgExecutor<'_>, tenant_id: TenantId) -> DbResult<u64> {
    Ok(
        sqlx::query("delete from traffic_events where tenant_id = $1")
            .bind(tenant_id)
            .execute(db)
            .await?
            .rows_affected(),
    )
}

// ---------------------------------------------------------------------------
// Search Console
// ---------------------------------------------------------------------------

/// One Search Console row (a query on a page, one day).
#[derive(Debug, Clone, PartialEq)]
pub struct QueryStat {
    pub query: String,
    pub page: String,
    pub clicks: i32,
    pub impressions: i32,
    /// Average position × impressions.
    pub position_sum: f64,
}

/// Replaces the statistics of `day` with `rows` (one transaction).
pub async fn replace_query_stats(
    pool: &sqlx::PgPool,
    tenant_id: TenantId,
    day: NaiveDate,
    rows: &[QueryStat],
) -> DbResult<u64> {
    let mut tx = pool.begin().await?;
    sqlx::query("delete from search_query_stats where tenant_id = $1 and day = $2")
        .bind(tenant_id)
        .bind(day)
        .execute(&mut *tx)
        .await?;
    let mut written = 0;
    for chunk in rows.chunks(2000) {
        let queries: Vec<&str> = chunk.iter().map(|r| r.query.as_str()).collect();
        let pages: Vec<&str> = chunk.iter().map(|r| r.page.as_str()).collect();
        let clicks: Vec<i32> = chunk.iter().map(|r| r.clicks).collect();
        let impressions: Vec<i32> = chunk.iter().map(|r| r.impressions).collect();
        let positions: Vec<f64> = chunk.iter().map(|r| r.position_sum).collect();
        written += sqlx::query(
            "insert into search_query_stats
               (tenant_id, day, query, page, clicks, impressions, position_sum)
             select $1, $2, left(q, 300), left(p, 600), c, i, s
             from unnest($3::text[], $4::text[], $5::int4[], $6::int4[], $7::float8[])
                  as t(q, p, c, i, s)
             where q <> '' and p <> ''
             on conflict (tenant_id, day, query, page) do update
               set clicks = search_query_stats.clicks + excluded.clicks,
                   impressions = search_query_stats.impressions + excluded.impressions,
                   position_sum = search_query_stats.position_sum + excluded.position_sum",
        )
        .bind(tenant_id)
        .bind(day)
        .bind(&queries)
        .bind(&pages)
        .bind(&clicks)
        .bind(&impressions)
        .bind(&positions)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    }
    tx.commit().await?;
    Ok(written)
}

/// Search totals of a range.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, FromRow)]
pub struct SearchTotals {
    pub clicks: i64,
    pub impressions: i64,
    /// Impression-weighted average position (0 without impressions).
    pub position: f64,
}

/// Totals of `[from, to]`.
pub async fn search_totals(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    from: NaiveDate,
    to: NaiveDate,
) -> DbResult<SearchTotals> {
    Ok(sqlx::query_as::<_, SearchTotals>(
        "select coalesce(sum(clicks), 0)::bigint as clicks,
                coalesce(sum(impressions), 0)::bigint as impressions,
                coalesce(sum(position_sum) / nullif(sum(impressions), 0), 0)::float8 as position
         from search_query_stats where tenant_id = $1 and day between $2 and $3",
    )
    .bind(tenant_id)
    .bind(from)
    .bind(to)
    .fetch_one(db)
    .await?)
}

/// A query or a page with its search performance.
#[derive(Debug, Clone, PartialEq, Serialize, FromRow)]
pub struct SearchRow {
    /// The query text or the page URL.
    pub key: String,
    pub clicks: i64,
    pub impressions: i64,
    pub position: f64,
    /// Clicks in the previous range of the same length.
    pub prev_clicks: i64,
}

/// What [`search_breakdown`] groups by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchDimension {
    Query,
    Page,
}

/// Top queries / pages of `[from, to]`, most clicked first, compared with
/// the range of the same length right before it. `page` narrows queries to
/// one page URL, `query` narrows pages to one query.
pub async fn search_breakdown(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    from: NaiveDate,
    to: NaiveDate,
    dim: SearchDimension,
    only: Option<&str>,
    limit: i64,
) -> DbResult<Vec<SearchRow>> {
    let (key, other) = match dim {
        SearchDimension::Query => ("query", "page"),
        SearchDimension::Page => ("page", "query"),
    };
    let sql = format!(
        "select {key} as key,
                coalesce(sum(clicks) filter (where day >= $2), 0)::bigint as clicks,
                coalesce(sum(impressions) filter (where day >= $2), 0)::bigint as impressions,
                coalesce(sum(position_sum) filter (where day >= $2)
                         / nullif(sum(impressions) filter (where day >= $2), 0), 0)::float8 as position,
                coalesce(sum(clicks) filter (where day < $2), 0)::bigint as prev_clicks
         from search_query_stats
         where tenant_id = $1 and day between $2 - ($3::date - $2::date + 1) and $3
           and ($4::text is null or {other} = $4)
         group by 1
         having coalesce(sum(impressions) filter (where day >= $2), 0) > 0
         order by clicks desc, impressions desc, key
         limit $5"
    );
    Ok(sqlx::query_as::<_, SearchRow>(&sql)
        .bind(tenant_id)
        .bind(from)
        .bind(to)
        .bind(only)
        .bind(limit.clamp(1, 5000))
        .fetch_all(db)
        .await?)
}

/// Clicks and impressions of one day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, FromRow)]
pub struct SearchDayRow {
    pub day: NaiveDate,
    pub clicks: i64,
    pub impressions: i64,
}

/// One row per day of `[from, to]` (missing days as zeros).
pub async fn search_daily(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
    from: NaiveDate,
    to: NaiveDate,
) -> DbResult<Vec<SearchDayRow>> {
    Ok(sqlx::query_as::<_, SearchDayRow>(
        "select d::date as day,
                coalesce(sum(s.clicks), 0)::bigint as clicks,
                coalesce(sum(s.impressions), 0)::bigint as impressions
         from generate_series($2::date, $3::date, interval '1 day') d
         left join search_query_stats s on s.tenant_id = $1 and s.day = d::date
         group by d order by d",
    )
    .bind(tenant_id)
    .bind(from)
    .bind(to)
    .fetch_all(db)
    .await?)
}

/// First and last day that has Search Console data.
pub async fn search_days(
    db: impl PgExecutor<'_>,
    tenant_id: TenantId,
) -> DbResult<Option<(NaiveDate, NaiveDate)>> {
    let row: (Option<NaiveDate>, Option<NaiveDate>) =
        sqlx::query_as("select min(day), max(day) from search_query_stats where tenant_id = $1")
            .bind(tenant_id)
            .fetch_one(db)
            .await?;
    Ok(row.0.zip(row.1))
}

/// Deletes Search Console rows older than `keep_days` (all companies).
pub async fn purge_query_stats(db: impl PgExecutor<'_>, keep_days: i32) -> DbResult<u64> {
    Ok(
        sqlx::query("delete from search_query_stats where day < current_date - $1::int")
            .bind(keep_days.max(1))
            .execute(db)
            .await?
            .rows_affected(),
    )
}

/// Deletes the Search Console rows of a company (on disconnect).
pub async fn delete_query_stats(db: impl PgExecutor<'_>, tenant_id: TenantId) -> DbResult<u64> {
    Ok(
        sqlx::query("delete from search_query_stats where tenant_id = $1")
            .bind(tenant_id)
            .execute(db)
            .await?
            .rows_affected(),
    )
}
