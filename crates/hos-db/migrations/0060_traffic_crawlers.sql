-- 0060: visits of search-engine and AI crawlers.
--
-- `traffic_crawler_hits`: how often a named crawler fetched a storefront
-- address on a day (counted by the web server; crawlers run no script, so
-- the page-view beacon never sees them). Only crawlers on the built-in list
-- (hos-web `traffic::crawler_of`) and only successful responses are counted;
-- neither an address nor a full user agent is stored.

create table traffic_crawler_hits (
    tenant_id uuid not null references tenants (id) on delete cascade,
    day       date not null,
    crawler   text not null check (length(crawler) between 1 and 40),
    kind      text not null check (kind in ('search', 'ai', 'other')),
    path      text not null check (length(path) between 1 and 300),
    hits      integer not null default 0 check (hits >= 0),
    last_at   timestamptz not null default now(),
    primary key (tenant_id, day, crawler, path)
);
