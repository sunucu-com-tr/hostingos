//! Traffic (`/admin/traffic*`): who visits the storefront, which pages they
//! read, where they come from and which searches bring them.
//!
//! | Page | Permission | Content |
//! |---|---|---|
//! | `/admin/traffic` | `reports.view` | visitors / visits / views per day, channels, sources, pages, landing pages, campaigns, devices, countries |
//! | `/admin/traffic/search` | `reports.view` | Google Search Console: clicks, impressions, position; queries and pages (once connected) |
//! | `/admin/traffic/settings` | `settings.manage` | measurement switch, Google tag, search-engine verification, Search Console connection |
//!
//! The numbers come from the first-party beacon (`crate::traffic`) and the
//! `sync_search_console` task (`hos_billing::search_console`). Each table has
//! a CSV export (`?format=csv&table=…`).

use askama::Template;
use axum::Router;
use axum::extract::{Query, State};
use axum::response::Response;
use axum::routing::{get, post};
use chrono::{Duration, NaiveDate};
use hos_auth::rbac::Permission;
use hos_billing::search_console::{Connection, SyncState};
use hos_core::CoreError;
use hos_core::domain::Locale;
use hos_db::repo::platform;
use hos_db::repo::traffic::{
    self as repo, CrawlerPage, DayRow, DimRow, Dimension, SearchDimension, SearchRow, SearchTotals,
    Totals,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;

use super::chart::{self, Point};
use super::common::{self, Audit, FormData, csv_response};
use crate::error::AppResult;
use crate::extract::{CurrentStaff, RequirePermission, perm};
use crate::forms::FormErrors;
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::traffic::{
    COOKIE_POLICY_KEY, ENABLED_KEY, GOOGLE_TAG_KEY, VERIFY_BING_KEY, VERIFY_GOOGLE_KEY,
    VERIFY_YANDEX_KEY,
};
use crate::view::{NavItem, PageCtx, render, render_status};

const BASE: &str = "/admin/traffic";
const SEARCH: &str = "/admin/traffic/search";
const SETTINGS: &str = "/admin/traffic/settings";
const CRAWLERS: &str = "/admin/traffic/crawlers";
const LIVE: &str = "/admin/traffic/live";
/// "On the site now": visitors with a page view in these minutes.
const LIVE_MINUTES: i32 = 5;
/// Longest accepted range.
const MAX_DAYS: i64 = 800;
/// Range presets (days).
const PRESETS: [i64; 4] = [7, 28, 90, 365];

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(BASE, get(overview))
        .route(SEARCH, get(search))
        .route(CRAWLERS, get(crawlers))
        .route(LIVE, get(live))
        .route(SETTINGS, get(settings).post(save_settings))
        .route("/admin/traffic/settings/delete", post(delete_data))
        .route("/admin/traffic/search-console", post(connect))
        .route("/admin/traffic/search-console/sync", post(sync))
        .route("/admin/traffic/search-console/disconnect", post(disconnect))
}

// ---------------------------------------------------------------------------
// range
// ---------------------------------------------------------------------------

/// Query string of the report pages.
#[derive(Debug, Default, Deserialize)]
pub struct TrafficQuery {
    #[serde(default)]
    days: Option<String>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    table: Option<String>,
    /// Search page: only the queries of this page URL.
    #[serde(default)]
    page: Option<String>,
    /// Search page: only the pages of this query.
    #[serde(default)]
    q: Option<String>,
}

/// The chosen range and the one right before it (for comparisons).
#[derive(Debug, Clone)]
pub struct Range {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub prev_from: NaiveDate,
    pub prev_to: NaiveDate,
    /// The preset in use (`0` for a custom range).
    pub preset: i64,
    /// Query string that reproduces the range.
    pub qs: String,
    pub csv: bool,
    pub table: String,
}

impl Range {
    fn days(&self) -> i64 {
        (self.to - self.from).num_days() + 1
    }
}

fn range(q: &TrafficQuery, today: NaiveDate) -> Range {
    let parse = |s: &Option<String>| {
        s.as_deref()
            .filter(|s| !s.is_empty())
            .and_then(|s| NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d").ok())
    };
    let custom = parse(&q.from).zip(parse(&q.to));
    let (from, to, preset) = match custom {
        Some((a, b)) => {
            let (a, b) = if a <= b { (a, b) } else { (b, a) };
            let b = b.min(today);
            let a = a.min(b).max(b - Duration::days(MAX_DAYS - 1));
            (a, b, 0)
        }
        None => {
            let days = q
                .days
                .as_deref()
                .and_then(|d| d.parse::<i64>().ok())
                .filter(|d| PRESETS.contains(d))
                .unwrap_or(28);
            (today - Duration::days(days - 1), today, days)
        }
    };
    let len = (to - from).num_days() + 1;
    let qs = if preset > 0 {
        format!("days={preset}")
    } else {
        format!("from={from}&to={to}")
    };
    Range {
        from,
        to,
        prev_from: from - Duration::days(len),
        prev_to: from - Duration::days(1),
        preset,
        qs,
        csv: q.format.as_deref() == Some("csv"),
        table: q.table.clone().unwrap_or_default(),
    }
}

/// One range preset link.
pub struct Preset {
    pub label: String,
    pub href: String,
    pub active: bool,
}

/// Shared page parts.
pub struct Shell {
    pub tabs: Vec<NavItem>,
    pub active: String,
    pub range: Range,
    pub presets: Vec<Preset>,
    /// Path of this page (form action, export links).
    pub path: &'static str,
    /// Extra query pairs kept by the range form (`page`, `q`).
    pub keep: Vec<(&'static str, String)>,
}

impl Shell {
    /// CSV export link of `table`.
    pub fn export(&self, table: &str) -> String {
        let mut out = format!("{}?{}", self.path, self.range.qs);
        for (k, v) in &self.keep {
            out.push_str(&format!(
                "&{k}={}",
                url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>()
            ));
        }
        out.push_str(&format!("&format=csv&table={table}"));
        out
    }
}

fn tabs(ctx: &PageCtx, qs: &str) -> Vec<NavItem> {
    let mut items = vec![
        ("traffic.tabs.overview", format!("{BASE}?{qs}")),
        ("traffic.tabs.search", format!("{SEARCH}?{qs}")),
        ("traffic.tabs.crawlers", format!("{CRAWLERS}?{qs}")),
    ];
    if ctx.allows(Permission::SETTINGS_MANAGE) {
        items.push(("traffic.tabs.settings", SETTINGS.to_owned()));
    }
    common::tabs(ctx, &items)
}

fn shell(
    ctx: &mut PageCtx,
    staff: &CurrentStaff,
    r: Range,
    path: &'static str,
    keep: Vec<(&'static str, String)>,
) -> Shell {
    let title = ctx.t("traffic.title");
    common::page(ctx, staff, &title, &[]);
    let presets = PRESETS
        .iter()
        .map(|d| Preset {
            label: ctx.tv("traffic.range.days", "count", d),
            href: ctx.url(format!("{path}?days={d}")),
            active: r.preset == *d,
        })
        .collect();
    Shell {
        tabs: tabs(ctx, &r.qs),
        active: ctx.url(format!("{path}?{}", r.qs)),
        range: r,
        presets,
        path,
        keep,
    }
}

/// Axis label of a day: `07.11` / `11-07`.
fn short_day(d: NaiveDate, tr: bool) -> String {
    use chrono::Datelike as _;
    if tr {
        format!("{:02}.{:02}", d.day(), d.month())
    } else {
        format!("{:02}-{:02}", d.month(), d.day())
    }
}

/// Change of `now` against `before` in percent (`None` without a base).
fn delta(now: i64, before: i64) -> Option<i64> {
    (before > 0).then(|| ((now - before) * 100 + before / 2).div_euclid(before))
}

/// A headline number with its change against the previous range.
pub struct Kpi {
    pub label: String,
    pub value: String,
    /// `+12 %` / `−4 %`, empty without a previous value.
    pub change: String,
    /// `up`, `down` or empty.
    pub tone: &'static str,
}

fn kpi(ctx: &PageCtx, key: &str, value: String, change: Option<i64>, lower_is_better: bool) -> Kpi {
    let (text, tone) = match change {
        None => (String::new(), ""),
        Some(0) => (ctx.tv2("traffic.change", "sign", "", "value", "0"), ""),
        Some(c) => {
            let sign = if c > 0 { "+" } else { "−" };
            let good = (c > 0) != lower_is_better;
            (
                ctx.tv2("traffic.change", "sign", sign, "value", c.abs()),
                if good { "up" } else { "down" },
            )
        }
    };
    Kpi {
        label: ctx.t(key),
        value,
        change: text,
        tone,
    }
}

// ---------------------------------------------------------------------------
// on the site now
// ---------------------------------------------------------------------------

/// A visitor of the last minutes.
pub struct LiveRow {
    pub path: String,
    /// Channel, with the source when there is one.
    pub source: String,
    pub device: String,
    pub views: i64,
    /// "40 s ago" / "3 min ago".
    pub ago: String,
}

/// The "on the site now" panel.
pub struct Live {
    pub minutes: i32,
    /// Visitors of the last [`LIVE_MINUTES`].
    pub visitors: usize,
    /// Visitors of the last half hour.
    pub half_hour: usize,
    pub rows: Vec<LiveRow>,
}

async fn live_now(state: &AppState, tenant: &Tenant, ctx: &PageCtx) -> AppResult<Live> {
    let all = repo::live(&state.pool, tenant.id, 30, 500).await?;
    let now = chrono::Utc::now();
    let recent =
        |v: &&repo::LiveVisitor| (now - v.last_at).num_seconds() < i64::from(LIVE_MINUTES) * 60;
    let rows: Vec<LiveRow> = all
        .iter()
        .filter(recent)
        .take(50)
        .map(|v| {
            let secs = (now - v.last_at).num_seconds().max(0);
            let channel = channel_label(ctx, &v.channel);
            LiveRow {
                path: v.path.clone(),
                source: if v.source.is_empty() {
                    channel
                } else {
                    format!("{channel} · {}", v.source)
                },
                device: device_label(ctx, &v.device),
                views: v.views,
                ago: if secs < 60 {
                    ctx.tv("traffic.live.seconds", "count", secs)
                } else {
                    ctx.tv("traffic.live.minutes", "count", secs / 60)
                },
            }
        })
        .collect();
    Ok(Live {
        minutes: LIVE_MINUTES,
        visitors: all.iter().filter(recent).count(),
        half_hour: all.len(),
        rows,
    })
}

#[derive(Template)]
#[template(path = "admin/traffic/_live.html")]
struct LivePage {
    ctx: PageCtx,
    live: Live,
}

/// The panel alone: the overview refreshes it every half minute.
async fn live(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::ReportsView>,
    ctx: PageCtx,
) -> AppResult<Response> {
    let live = live_now(&state, &tenant, &ctx).await?;
    render(&LivePage { ctx, live })
}

// ---------------------------------------------------------------------------
// crawlers
// ---------------------------------------------------------------------------

/// A crawler of the range.
pub struct CrawlerLine {
    pub name: String,
    pub kind: String,
    pub hits: i64,
    pub pages: i64,
    pub last: String,
    pub share: i64,
}

#[derive(Template)]
#[template(path = "admin/traffic/crawlers.html")]
struct CrawlersPage {
    ctx: PageCtx,
    s: Shell,
    kpis: Vec<Kpi>,
    chart_svg: String,
    crawlers: Vec<CrawlerLine>,
    ai_pages: Vec<CrawlerPage>,
    search_pages: Vec<CrawlerPage>,
}

async fn crawlers(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::ReportsView>,
    Query(q): Query<TrafficQuery>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let r = range(&q, common::today(&tenant.timezone));
    let db = &state.pool;
    let id = tenant.id;
    if r.csv {
        let kind = if r.table == "search" { "search" } else { "ai" };
        let rows = repo::crawler_pages(db, id, r.from, r.to, kind, 5000).await?;
        return Ok(csv_response(
            "crawler-pages.csv",
            &[
                ctx.t("traffic.crawlers.page"),
                ctx.t("traffic.crawlers.hits"),
                ctx.t("traffic.crawlers.name"),
            ],
            &rows
                .iter()
                .map(|x| vec![x.path.clone(), x.hits.to_string(), x.crawlers.clone()])
                .collect::<Vec<_>>(),
        ));
    }
    let list = repo::crawlers(db, id, r.from, r.to).await?;
    let before = repo::crawlers(db, id, r.prev_from, r.prev_to).await?;
    let sum = |rows: &[repo::CrawlerRow], kind: &str| -> i64 {
        rows.iter().filter(|c| c.kind == kind).map(|c| c.hits).sum()
    };
    let kpis = ["ai", "search", "other"]
        .iter()
        .map(|k| {
            kpi(
                &ctx,
                &format!("traffic.crawlers.kind.{k}"),
                ctx.num(sum(&list, k)),
                delta(sum(&list, k), sum(&before, k)),
                false,
            )
        })
        .collect();
    let tr = ctx.locale == Locale::Tr;
    let ai_days = repo::crawler_daily(db, id, r.from, r.to, "ai").await?;
    let chart_svg = if ai_days.is_empty() {
        String::new()
    } else {
        // Every day of the range, also the ones without a fetch.
        let mut points = Vec::new();
        let mut d = r.from;
        while d <= r.to {
            let v = ai_days.iter().find(|(day, _)| *day == d).map_or(0, |x| x.1);
            points.push((d, v));
            d += Duration::days(1);
        }
        let size = if r.days() > 62 { 7 } else { 1 };
        let points: Vec<Point> = points
            .chunks(size)
            .map(|c| {
                let v: i64 = c.iter().map(|x| x.1).sum();
                Point {
                    label: short_day(c[0].0, tr),
                    value: Decimal::from(v),
                    display: ctx.num(v),
                }
            })
            .collect();
        chart::columns(&points, &ctx.t("traffic.crawlers.ai_per_day"), tr)
    };
    let max = list.iter().map(|c| c.hits).max().unwrap_or(0).max(1);
    let crawlers = list
        .iter()
        .map(|c| CrawlerLine {
            name: c.crawler.clone(),
            kind: ctx.t(&format!("traffic.crawlers.kind.{}", c.kind)),
            hits: c.hits,
            pages: c.pages,
            last: ctx.datetime(&c.last_at),
            share: (c.hits * 100 / max).clamp(1, 100),
        })
        .collect();
    let ai_pages = repo::crawler_pages(db, id, r.from, r.to, "ai", 25).await?;
    let search_pages = repo::crawler_pages(db, id, r.from, r.to, "search", 25).await?;
    let s = shell(&mut ctx, &staff, r, CRAWLERS, Vec::new());
    render(&CrawlersPage {
        ctx,
        s,
        kpis,
        chart_svg,
        crawlers,
        ai_pages,
        search_pages,
    })
}

// ---------------------------------------------------------------------------
// overview
// ---------------------------------------------------------------------------

/// A ranked table of the overview.
pub struct Section {
    /// Stable name (CSV `table=` value, element id).
    pub id: &'static str,
    pub title: String,
    pub lead: String,
    /// Header of the first column.
    pub head: String,
    pub rows: Vec<Row>,
    /// Second column header (empty = no second column).
    pub extra_head: String,
}

/// One row of a [`Section`].
pub struct Row {
    pub label: String,
    /// Storefront link of a path row.
    pub href: String,
    pub extra: String,
    pub visitors: i64,
    pub views: i64,
    /// Share of the section's busiest row, 0–100 (bar width).
    pub share: i64,
}

#[derive(Template)]
#[template(path = "admin/traffic/overview.html")]
struct OverviewPage {
    ctx: PageCtx,
    s: Shell,
    measuring: bool,
    kpis: Vec<Kpi>,
    chart_svg: String,
    days: Vec<DayRow>,
    channels_svg: String,
    sections: Vec<Section>,
    empty: bool,
    live: Live,
}
crate::page!(OverviewPage, LivePage, CrawlersPage);

impl OverviewPage {
    fn day(&self, d: &NaiveDate) -> String {
        hos_billing::format::date(*d, self.ctx.locale)
    }
}

fn channel_label(ctx: &PageCtx, channel: &str) -> String {
    ctx.t(&format!("traffic.channel.{channel}"))
}

fn device_label(ctx: &PageCtx, device: &str) -> String {
    ctx.t(&format!("traffic.device.{device}"))
}

/// Sums consecutive days into buckets of `size` days (chart only).
fn buckets(days: &[DayRow], size: usize) -> Vec<(NaiveDate, i64)> {
    days.chunks(size.max(1))
        .map(|c| (c[0].day, c.iter().map(|d| d.visitors).sum()))
        .collect()
}

fn section(
    ctx: &PageCtx,
    id: &'static str,
    rows: Vec<DimRow>,
    label: impl Fn(&DimRow) -> String,
    extra: impl Fn(&DimRow) -> String,
    link: bool,
    has_extra: bool,
) -> Section {
    let max = rows.iter().map(|r| r.visitors).max().unwrap_or(0).max(1);
    Section {
        id,
        title: ctx.t(&format!("traffic.sections.{id}")),
        lead: ctx.t(&format!("traffic.sections.{id}_lead")),
        head: ctx.t(&format!("traffic.sections.{id}_head")),
        extra_head: if has_extra {
            ctx.t(&format!("traffic.sections.{id}_extra"))
        } else {
            String::new()
        },
        rows: rows
            .iter()
            .map(|r| Row {
                label: label(r),
                href: if link { r.key.clone() } else { String::new() },
                extra: extra(r),
                visitors: r.visitors,
                views: r.views,
                share: (r.visitors * 100 / max).clamp(1, 100),
            })
            .collect(),
    }
}

async fn overview(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::ReportsView>,
    Query(q): Query<TrafficQuery>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let r = range(&q, common::today(&tenant.timezone));
    let db = &state.pool;
    let id = tenant.id;
    let dim = |d: Dimension, limit: i64| repo::breakdown(db, id, r.from, r.to, d, limit);
    if r.csv {
        let (name, d, limit) = match r.table.as_str() {
            "landing" => ("landing-pages.csv", Dimension::Landing, 5000),
            "sources" => ("sources.csv", Dimension::Source, 5000),
            "campaigns" => ("campaigns.csv", Dimension::Campaign, 5000),
            "channels" => ("channels.csv", Dimension::Channel, 50),
            "countries" => ("countries.csv", Dimension::Country, 500),
            "days" => {
                let days = repo::daily(db, id, r.from, r.to).await?;
                return Ok(csv_response(
                    "traffic-days.csv",
                    &[
                        ctx.t("admin.common.date"),
                        ctx.t("traffic.visitors"),
                        ctx.t("traffic.visits"),
                        ctx.t("traffic.views"),
                    ],
                    &days
                        .iter()
                        .map(|d| {
                            vec![
                                d.day.to_string(),
                                d.visitors.to_string(),
                                d.visits.to_string(),
                                d.views.to_string(),
                            ]
                        })
                        .collect::<Vec<_>>(),
                ));
            }
            _ => ("pages.csv", Dimension::Page, 5000),
        };
        let rows = dim(d, limit).await?;
        return Ok(csv_response(
            name,
            &[
                ctx.t("traffic.csv.key"),
                ctx.t("traffic.csv.extra"),
                ctx.t("traffic.visitors"),
                ctx.t("traffic.visits"),
                ctx.t("traffic.views"),
            ],
            &rows
                .iter()
                .map(|x| {
                    vec![
                        x.key.clone(),
                        x.extra.clone(),
                        x.visitors.to_string(),
                        x.visits.to_string(),
                        x.views.to_string(),
                    ]
                })
                .collect::<Vec<_>>(),
        ));
    }
    let now: Totals = repo::totals(db, id, r.from, r.to).await?;
    let before: Totals = repo::totals(db, id, r.prev_from, r.prev_to).await?;
    let days = repo::daily(db, id, r.from, r.to).await?;
    let per_visit = |t: &Totals| {
        if t.visits > 0 {
            Decimal::new(t.views * 10 / t.visits, 1)
        } else {
            Decimal::ZERO
        }
    };
    let tr = ctx.locale == Locale::Tr;
    let decimal = |d: Decimal| {
        let s = d.to_string();
        if tr { s.replace('.', ",") } else { s }
    };
    let kpis = vec![
        kpi(
            &ctx,
            "traffic.visitors",
            ctx.num(now.visitors),
            delta(now.visitors, before.visitors),
            false,
        ),
        kpi(
            &ctx,
            "traffic.visits",
            ctx.num(now.visits),
            delta(now.visits, before.visits),
            false,
        ),
        kpi(
            &ctx,
            "traffic.views",
            ctx.num(now.views),
            delta(now.views, before.views),
            false,
        ),
        kpi(
            &ctx,
            "traffic.views_per_visit",
            decimal(per_visit(&now)),
            None,
            false,
        ),
    ];
    // Daily columns up to ~two months, weekly beyond.
    let size = if r.days() > 62 { 7 } else { 1 };
    let points: Vec<Point> = buckets(&days, size)
        .into_iter()
        .map(|(day, visitors)| Point {
            label: short_day(day, tr),
            value: Decimal::from(visitors),
            display: ctx.num(visitors),
        })
        .collect();
    let empty = now.views == 0;
    let chart_svg = if empty {
        String::new()
    } else {
        chart::columns(&points, &ctx.t("traffic.visitors"), tr)
    };
    let channels = dim(Dimension::Channel, 20).await?;
    let channels_svg = if channels.is_empty() {
        String::new()
    } else {
        chart::hbars(
            &channels
                .iter()
                .map(|c| Point {
                    label: channel_label(&ctx, &c.key),
                    value: Decimal::from(c.visitors),
                    display: ctx.num(c.visitors),
                })
                .collect::<Vec<_>>(),
            &ctx.t("traffic.sections.channels"),
        )
    };
    let none = |_: &DimRow| String::new();
    let key = |x: &DimRow| x.key.clone();
    let sections = vec![
        section(
            &ctx,
            "sources",
            dim(Dimension::Source, 15).await?,
            key,
            |x| channel_label(&ctx, &x.extra),
            false,
            true,
        ),
        section(
            &ctx,
            "pages",
            dim(Dimension::Page, 20).await?,
            key,
            none,
            true,
            false,
        ),
        section(
            &ctx,
            "landing",
            dim(Dimension::Landing, 15).await?,
            key,
            none,
            true,
            false,
        ),
        section(
            &ctx,
            "campaigns",
            dim(Dimension::Campaign, 10).await?,
            key,
            |x| x.extra.clone(),
            false,
            true,
        ),
        section(
            &ctx,
            "devices",
            dim(Dimension::Device, 5).await?,
            |x| device_label(&ctx, &x.key),
            none,
            false,
            false,
        ),
        section(
            &ctx,
            "browsers",
            dim(Dimension::Browser, 8).await?,
            key,
            none,
            false,
            false,
        ),
        section(
            &ctx,
            "systems",
            dim(Dimension::Os, 8).await?,
            key,
            none,
            false,
            false,
        ),
        section(
            &ctx,
            "countries",
            dim(Dimension::Country, 10).await?,
            key,
            none,
            false,
            false,
        ),
        section(
            &ctx,
            "languages",
            dim(Dimension::Locale, 5).await?,
            |x| x.key.to_uppercase(),
            none,
            false,
            false,
        ),
    ]
    .into_iter()
    .filter(|s| !s.rows.is_empty())
    .collect();
    let measuring = ctx.tags.measure;
    let live = live_now(&state, &tenant, &ctx).await?;
    let s = shell(&mut ctx, &staff, r, BASE, Vec::new());
    render(&OverviewPage {
        live,
        ctx,
        s,
        measuring,
        kpis,
        chart_svg,
        days,
        channels_svg,
        sections,
        empty,
    })
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

/// A query or page row of the search report.
pub struct SearchLine {
    pub key: String,
    /// Drill-down link (queries of a page / pages of a query).
    pub href: String,
    pub clicks: i64,
    pub impressions: i64,
    pub ctr: String,
    pub position: String,
    pub change: String,
    pub tone: &'static str,
}

#[derive(Template)]
#[template(path = "admin/traffic/search.html")]
struct SearchPage {
    ctx: PageCtx,
    s: Shell,
    conn: Connection,
    can_manage: bool,
    kpis: Vec<Kpi>,
    chart_svg: String,
    queries: Vec<SearchLine>,
    pages: Vec<SearchLine>,
    /// Active drill-down.
    only_page: String,
    only_query: String,
    /// Newest day with data.
    newest: String,
    /// Link without the drill-down.
    clear_href: String,
    empty: bool,
}
crate::page!(SearchPage);

fn percent(part: i64, whole: i64, tr: bool) -> String {
    if whole <= 0 {
        return "—".into();
    }
    let v = Decimal::new(part * 1000 / whole, 1).to_string();
    format!("{} %", if tr { v.replace('.', ",") } else { v })
}

fn position(p: f64, tr: bool) -> String {
    if p <= 0.0 {
        return "—".into();
    }
    let v = format!("{p:.1}");
    if tr { v.replace('.', ",") } else { v }
}

fn search_lines(
    ctx: &PageCtx,
    rows: &[SearchRow],
    href: impl Fn(&str) -> String,
) -> Vec<SearchLine> {
    let tr = ctx.locale == Locale::Tr;
    rows.iter()
        .map(|r| {
            let diff = r.clicks - r.prev_clicks;
            SearchLine {
                key: r.key.clone(),
                href: href(&r.key),
                clicks: r.clicks,
                impressions: r.impressions,
                ctr: percent(r.clicks, r.impressions, tr),
                position: position(r.position, tr),
                change: match diff {
                    0 => String::new(),
                    d if d > 0 => format!("+{d}"),
                    d => format!("−{}", d.abs()),
                },
                tone: match diff {
                    0 => "",
                    d if d > 0 => "up",
                    _ => "down",
                },
            }
        })
        .collect()
}

async fn search(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::ReportsView>,
    Query(q): Query<TrafficQuery>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let today = common::today(&tenant.timezone);
    let db = &state.pool;
    let id = tenant.id;
    let conn = state.billing.search_console(id).await?;
    let span = repo::search_days(db, id).await?;
    // Search Console is two to three days behind: a preset range ends at
    // the newest day that has data, so "last 28 days" is 28 days of data.
    let mut shifted = TrafficQuery {
        days: q.days.clone(),
        from: q.from.clone(),
        to: q.to.clone(),
        format: q.format.clone(),
        table: q.table.clone(),
        page: None,
        q: None,
    };
    let anchor = match (&shifted.from, &shifted.to, span) {
        (None, None, Some((_, newest))) => newest.min(today),
        _ => today,
    };
    if shifted.from.as_deref().is_some_and(str::is_empty) {
        shifted.from = None;
    }
    let r = range(&shifted, anchor);
    let only_page = q.page.clone().unwrap_or_default();
    let only_query = q.q.clone().unwrap_or_default();
    let page_filter = (!only_page.is_empty()).then_some(only_page.as_str());
    let query_filter = (!only_query.is_empty()).then_some(only_query.as_str());
    let queries = repo::search_breakdown(
        db,
        id,
        r.from,
        r.to,
        SearchDimension::Query,
        page_filter,
        if r.csv { 5000 } else { 100 },
    )
    .await?;
    let pages = repo::search_breakdown(
        db,
        id,
        r.from,
        r.to,
        SearchDimension::Page,
        query_filter,
        if r.csv { 5000 } else { 50 },
    )
    .await?;
    let tr = ctx.locale == Locale::Tr;
    if r.csv {
        let (name, rows) = if r.table == "pages" {
            ("search-pages.csv", &pages)
        } else {
            ("search-queries.csv", &queries)
        };
        return Ok(csv_response(
            name,
            &[
                ctx.t("traffic.csv.key"),
                ctx.t("traffic.search.clicks"),
                ctx.t("traffic.search.impressions"),
                ctx.t("traffic.search.position"),
                ctx.t("traffic.search.prev_clicks"),
            ],
            &rows
                .iter()
                .map(|x| {
                    vec![
                        x.key.clone(),
                        x.clicks.to_string(),
                        x.impressions.to_string(),
                        format!("{:.1}", x.position),
                        x.prev_clicks.to_string(),
                    ]
                })
                .collect::<Vec<_>>(),
        ));
    }
    let now: SearchTotals = repo::search_totals(db, id, r.from, r.to).await?;
    let before: SearchTotals = repo::search_totals(db, id, r.prev_from, r.prev_to).await?;
    let kpis = vec![
        kpi(
            &ctx,
            "traffic.search.clicks",
            ctx.num(now.clicks),
            delta(now.clicks, before.clicks),
            false,
        ),
        kpi(
            &ctx,
            "traffic.search.impressions",
            ctx.num(now.impressions),
            delta(now.impressions, before.impressions),
            false,
        ),
        kpi(
            &ctx,
            "traffic.search.ctr",
            percent(now.clicks, now.impressions, tr),
            None,
            false,
        ),
        kpi(
            &ctx,
            "traffic.search.position",
            position(now.position, tr),
            (before.position > 0.0 && now.position > 0.0).then(|| {
                (((now.position - before.position) / before.position) * 100.0).round() as i64
            }),
            true,
        ),
    ];
    let days = repo::search_daily(db, id, r.from, r.to).await?;
    let size = if r.days() > 62 { 7 } else { 1 };
    let points: Vec<Point> = days
        .chunks(size)
        .map(|c| {
            let clicks: i64 = c.iter().map(|d| d.clicks).sum();
            Point {
                label: short_day(c[0].day, tr),
                value: Decimal::from(clicks),
                display: ctx.num(clicks),
            }
        })
        .collect();
    let empty = now.impressions == 0;
    let chart_svg = if empty {
        String::new()
    } else {
        chart::columns(&points, &ctx.t("traffic.search.clicks"), tr)
    };
    let enc = |v: &str| url::form_urlencoded::byte_serialize(v.as_bytes()).collect::<String>();
    let qs = r.qs.clone();
    let query_lines = search_lines(&ctx, &queries, |k| {
        ctx.url(format!("{SEARCH}?{qs}&q={}", enc(k)))
    });
    let page_lines = search_lines(&ctx, &pages, |k| {
        ctx.url(format!("{SEARCH}?{qs}&page={}", enc(k)))
    });
    let mut keep = Vec::new();
    if !only_page.is_empty() {
        keep.push(("page", only_page.clone()));
    }
    if !only_query.is_empty() {
        keep.push(("q", only_query.clone()));
    }
    let newest = span
        .map(|(_, d)| hos_billing::format::date(d, ctx.locale))
        .unwrap_or_default();
    let can_manage = ctx.allows(Permission::SETTINGS_MANAGE);
    let clear_href = ctx.url(format!("{SEARCH}?{}", r.qs));
    let s = shell(&mut ctx, &staff, r, SEARCH, keep);
    render(&SearchPage {
        ctx,
        s,
        conn,
        can_manage,
        kpis,
        chart_svg,
        queries: query_lines,
        pages: page_lines,
        only_page,
        only_query,
        newest,
        clear_href,
        empty,
    })
}

// ---------------------------------------------------------------------------
// settings
// ---------------------------------------------------------------------------

/// Settings form values.
#[derive(Debug, Clone, Default)]
pub struct TagForm {
    pub measure: bool,
    pub google_tag: String,
    pub verify_google: String,
    pub verify_bing: String,
    pub verify_yandex: String,
    pub cookie_policy: String,
}

#[derive(Template)]
#[template(path = "admin/traffic/settings.html")]
struct SettingsPage {
    ctx: PageCtx,
    tabs: Vec<NavItem>,
    active: String,
    form: TagForm,
    errors: FormErrors,
    conn: Connection,
    /// Property typed into the connect form.
    site: String,
    /// Suggested property for this site.
    site_hint: String,
    /// Last import, formatted.
    last_sync: String,
    stored_views: i64,
}
crate::page!(SettingsPage);

impl SettingsPage {
    fn state(&self) -> SyncState {
        self.conn.state.clone().unwrap_or_default()
    }
}

async fn settings_page(
    state: &AppState,
    tenant: &Tenant,
    staff: &CurrentStaff,
    mut ctx: PageCtx,
    form: Option<TagForm>,
    site: Option<String>,
    errors: FormErrors,
) -> AppResult<SettingsPage> {
    let title = ctx.t("traffic.settings.title");
    common::page(&mut ctx, staff, &title, &[("traffic.title", BASE)]);
    let form = match form {
        Some(f) => f,
        None => {
            let mut map = platform::get_settings(&state.pool, tenant.id, "traffic.").await?;
            map.extend(platform::get_settings(&state.pool, tenant.id, "seo.verify_").await?);
            let text = |k: &str| {
                map.get(k)
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned()
            };
            TagForm {
                measure: map
                    .get(ENABLED_KEY)
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true),
                google_tag: text(GOOGLE_TAG_KEY),
                verify_google: text(VERIFY_GOOGLE_KEY),
                verify_bing: text(VERIFY_BING_KEY),
                verify_yandex: text(VERIFY_YANDEX_KEY),
                cookie_policy: text(COOKIE_POLICY_KEY),
            }
        }
    };
    let conn = state.billing.search_console(tenant.id).await?;
    let last_sync = conn
        .state
        .as_ref()
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s.at).ok())
        .map(|t| ctx.datetime(&t.with_timezone(&chrono::Utc)))
        .unwrap_or_default();
    let host = url::Url::parse(&ctx.origin)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    let stored_views = repo::stored_views(&state.pool, tenant.id).await?;
    Ok(SettingsPage {
        tabs: tabs(&ctx, "days=28"),
        active: ctx.url(SETTINGS),
        form,
        errors,
        site: site.unwrap_or_else(|| conn.site.clone()),
        site_hint: format!("sc-domain:{}", host.strip_prefix("www.").unwrap_or(&host)),
        conn,
        last_sync,
        stored_views,
        ctx,
    })
}

async fn settings(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    ctx: PageCtx,
) -> AppResult<Response> {
    let page = settings_page(
        &state,
        &tenant,
        &staff,
        ctx,
        None,
        None,
        FormErrors::default(),
    )
    .await?;
    render(&page)
}

/// A verification field: the bare code, or the whole `<meta …>` tag the
/// search engine shows (its `content` value is taken).
fn verification_code(raw: &str) -> String {
    let raw = raw.trim();
    match raw.find("content=") {
        Some(i) => raw[i + 8..]
            .trim_start_matches(['"', '\''])
            .split(['"', '\''])
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned(),
        None => raw.to_owned(),
    }
}

async fn save_settings(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
    f: FormData,
) -> AppResult<Response> {
    let form = TagForm {
        measure: f.flag("measure"),
        google_tag: f.text("google_tag", 40).to_ascii_uppercase(),
        verify_google: verification_code(&f.text("verify_google", 400)),
        verify_bing: verification_code(&f.text("verify_bing", 400)),
        verify_yandex: verification_code(&f.text("verify_yandex", 400)),
        cookie_policy: f.text("cookie_policy", 300),
    };
    let mut errors = FormErrors::default();
    if !form.google_tag.is_empty() && !crate::traffic::valid_google_tag(&form.google_tag) {
        errors.add("google_tag", ctx.t("traffic.settings.google_tag_invalid"));
    }
    for (name, value) in [
        ("verify_google", &form.verify_google),
        ("verify_bing", &form.verify_bing),
        ("verify_yandex", &form.verify_yandex),
    ] {
        if !value.is_empty() && !crate::traffic::valid_verification(value) {
            errors.add(name, ctx.t("traffic.settings.verify_invalid"));
        }
    }
    if !form.cookie_policy.is_empty() && !crate::traffic::valid_policy_url(&form.cookie_policy) {
        errors.add(
            "cookie_policy",
            ctx.t("traffic.settings.cookie_policy_invalid"),
        );
    }
    if errors.any() {
        let page = settings_page(&state, &tenant, &staff, ctx, Some(form), None, errors).await?;
        return render_status(http::StatusCode::UNPROCESSABLE_ENTITY, &page);
    }
    let db = &state.pool;
    platform::set_setting(db, tenant.id, ENABLED_KEY, &json!(form.measure)).await?;
    for (key, value) in [
        (GOOGLE_TAG_KEY, &form.google_tag),
        (COOKIE_POLICY_KEY, &form.cookie_policy),
        (VERIFY_GOOGLE_KEY, &form.verify_google),
        (VERIFY_BING_KEY, &form.verify_bing),
        (VERIFY_YANDEX_KEY, &form.verify_yandex),
    ] {
        if value.is_empty() {
            platform::delete_setting(db, tenant.id, key).await?;
        } else {
            platform::set_setting(db, tenant.id, key, &json!(value)).await?;
        }
    }
    crate::traffic::invalidate(tenant.id);
    au.log(
        &state,
        "traffic.settings",
        None,
        json!({"measure": form.measure, "google_tag": form.google_tag}),
    )
    .await?;
    Ok(common::done(&ctx, SETTINGS, "admin.common.saved"))
}

/// `POST /admin/traffic/settings/delete` — removes every stored page view.
async fn delete_data(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
) -> AppResult<Response> {
    let removed = repo::delete_events(&state.pool, tenant.id).await?;
    repo::delete_crawler_hits(&state.pool, tenant.id).await?;
    au.log(&state, "traffic.delete", None, json!({"views": removed}))
        .await?;
    Ok(common::done(&ctx, SETTINGS, "traffic.settings.deleted"))
}

/// Text for a failed Search Console call: Google's own wording for a
/// rejected key or a missing permission is worth showing.
fn console_failure(ctx: &PageCtx, e: &CoreError) -> AppResult<String> {
    match e {
        CoreError::Integration(_) | CoreError::Validation(_) => {
            Ok(ctx.tv("admin.common.failed", "reason", e))
        }
        _ => common::failure_text(ctx, e),
    }
}

/// `POST /admin/traffic/search-console` — checks the key against Google,
/// stores it sealed and starts the first import.
async fn connect(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
    f: FormData,
) -> AppResult<Response> {
    let site = f.text("site", 300);
    let key = f.body("key", 16 * 1024);
    let mut errors = FormErrors::default();
    if hos_billing::search_console::normalize_site(&site).is_none() {
        errors.add("site", ctx.t("traffic.console.site_invalid"));
    }
    let stored = state.billing.search_console(tenant.id).await?;
    if key.trim().is_empty() && stored.account.is_empty() {
        errors.add("key", ctx.t("admin.common.required"));
    }
    if !errors.any() {
        match state
            .billing
            .connect_search_console(tenant.id, &site, &key)
            .await
        {
            Ok(conn) => {
                au.log(
                    &state,
                    "traffic.search_console_connect",
                    None,
                    json!({"site": conn.site, "account": conn.account}),
                )
                .await?;
                queue_sync(&state, &tenant).await?;
                return Ok(common::done(&ctx, SETTINGS, "traffic.console.connected"));
            }
            Err(e) => errors.add("key", console_failure(&ctx, &e)?),
        }
    }
    let page = settings_page(&state, &tenant, &staff, ctx, None, Some(site), errors).await?;
    render_status(http::StatusCode::UNPROCESSABLE_ENTITY, &page)
}

/// Queues one `sync_search_console` job for the company.
async fn queue_sync(state: &AppState, tenant: &Tenant) -> AppResult<()> {
    use hos_billing::jobs::{self as bjobs, JobKind, JobRequest, TenantPayload};
    let mut conn = state.pool.acquire().await?;
    // At most one manual import a minute per company.
    let req = JobRequest::new(
        JobKind::SyncSearchConsole,
        Some(tenant.id),
        &TenantPayload::default(),
    )
    .dedupe(format!(
        "search_console:{}:{}",
        tenant.id,
        chrono::Utc::now().timestamp() / 60
    ));
    bjobs::enqueue(&mut conn, req).await?;
    Ok(())
}

async fn sync(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::SettingsManage>,
    ctx: PageCtx,
) -> AppResult<Response> {
    queue_sync(&state, &tenant).await?;
    Ok(common::done(&ctx, SETTINGS, "traffic.console.queued"))
}

async fn disconnect(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
) -> AppResult<Response> {
    state.billing.disconnect_search_console(tenant.id).await?;
    au.log(&state, "traffic.search_console_disconnect", None, json!({}))
        .await?;
    Ok(common::done(&ctx, SETTINGS, "traffic.console.disconnected"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    #[test]
    fn ranges() {
        let today = d("2026-12-04");
        let r = range(&TrafficQuery::default(), today);
        assert_eq!((r.from, r.to, r.preset), (d("2026-11-07"), today, 28));
        assert_eq!((r.prev_from, r.prev_to), (d("2026-10-10"), d("2026-11-06")));
        let q = TrafficQuery {
            from: Some("2026-12-10".into()),
            to: Some("2026-12-01".into()),
            ..TrafficQuery::default()
        };
        let r = range(&q, today);
        assert_eq!((r.from, r.to, r.preset), (d("2026-12-01"), today, 0));
        let q = TrafficQuery {
            days: Some("5".into()),
            ..TrafficQuery::default()
        };
        assert_eq!(range(&q, today).preset, 28);
    }

    #[test]
    fn deltas_and_codes() {
        assert_eq!(delta(150, 100), Some(50));
        assert_eq!(delta(50, 100), Some(-50));
        assert_eq!(delta(5, 0), None);
        assert_eq!(
            verification_code(r#"<meta name="google-site-verification" content="abc_DEF-123" />"#),
            "abc_DEF-123"
        );
        assert_eq!(verification_code(" abc123xyz "), "abc123xyz");
    }
}
