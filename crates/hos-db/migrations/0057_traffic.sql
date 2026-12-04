-- 0057: visitor traffic measurement and Search Console statistics.
--
-- * `traffic_events`: one row per storefront page view, written by the
--   first-party beacon (`POST /hit`, hos-web `traffic`). No cookie and no
--   personal data: the address and the user agent are never stored; `visitor`
--   is a keyed hash of (day, address prefix, user agent) that changes every
--   day, so a visitor is unique within one day only. `day` is the calendar
--   day in the company's time zone. `entry` marks the first view of a visit
--   (a browser tab session); the acquisition columns (`channel`, `source`,
--   `medium`, `campaign`) are filled on every view of the visit so reports
--   can group either views or visits. Rows older than the retention period
--   are removed by the `cleanup` task.
-- * `search_query_stats`: Google Search Console performance per day, query
--   and page, filled by the `sync_search_console` task once the owner has
--   connected a service account. `position_sum` is the average position
--   multiplied by the impressions, so ranges aggregate correctly.

create table traffic_events (
    id          bigint generated always as identity primary key,
    tenant_id   uuid not null references tenants (id) on delete cascade,
    occurred_at timestamptz not null default now(),
    day         date not null,
    visitor     text not null check (length(visitor) between 8 and 64),
    entry       boolean not null default false,
    path        text not null check (length(path) between 1 and 300),
    locale      text not null default '' check (length(locale) <= 8),
    channel     text not null check (channel in (
                    'direct', 'organic', 'paid', 'ai', 'social', 'email', 'referral', 'campaign')),
    source      text not null default '' check (length(source) <= 120),
    medium      text not null default '' check (length(medium) <= 60),
    campaign    text not null default '' check (length(campaign) <= 120),
    device      text not null check (device in ('desktop', 'mobile', 'tablet')),
    browser     text not null default '' check (length(browser) <= 30),
    os          text not null default '' check (length(os) <= 30),
    country     text not null default '' check (country ~ '^([A-Z]{2})?$')
);

create index traffic_events_tenant_day_idx on traffic_events (tenant_id, day);
create index traffic_events_occurred_idx on traffic_events (occurred_at);

create table search_query_stats (
    tenant_id    uuid not null references tenants (id) on delete cascade,
    day          date not null,
    query        text not null check (length(query) between 1 and 300),
    page         text not null check (length(page) between 1 and 600),
    clicks       integer not null default 0 check (clicks >= 0),
    impressions  integer not null default 0 check (impressions >= 0),
    position_sum double precision not null default 0 check (position_sum >= 0),
    primary key (tenant_id, day, query, page)
);

create index search_query_stats_page_idx on search_query_stats (tenant_id, page, day);
