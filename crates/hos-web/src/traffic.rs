//! Visitor traffic measurement and third-party site tags.
//!
//! **Measurement** is first party and cookieless. Every storefront page loads
//! `static/js/app.js`, which sends one beacon per page view to `POST /hit`
//! (a small `text/plain` JSON body, so the request needs no CSRF token; the
//! handler accepts same-origin requests only). The handler stores one
//! `traffic_events` row and answers `204` at once. What is stored:
//!
//! * the path, the page language, the day in the company's time zone;
//! * the acquisition [`classify`] derives from the referrer and the landing
//!   URL's `utm_*` / click-id parameters (the script remembers both for the
//!   browser tab session, so every view of a visit carries the same source);
//! * device class, browser and operating system family from the user agent;
//! * the country, when a trusted proxy supplies it (`CF-IPCountry`);
//! * a visitor hash: `HMAC(server key, company, day, address prefix, user
//!   agent)`. It changes every day and cannot be turned back into an address.
//!
//! The address, the full referrer URL and the user agent are never stored.
//! Staff sessions, crawlers and the application areas (`/admin`, `/client`,
//! `/auth` …) are not counted.
//!
//! **Site tags** ([`SiteTags`], settings `traffic.*` / `seo.verify_*`): an
//! optional Google Tag Manager container or Google Analytics 4 measurement
//! ID and the search-engine ownership meta tags. The Google script is loaded
//! by `static/js/gtm.js` (no inline script); [`finish`] widens the
//! Content-Security-Policy of storefront pages for Google's hosts only when
//! an ID is configured.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Request, State};
use axum::http::header::{CONTENT_SECURITY_POLICY, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use hos_core::ids::TenantId;
use hos_db::repo::platform;
use hos_db::repo::traffic::{self, NewEvent};
use serde::Deserialize;
use serde_json::Value;

use crate::extract::ClientIp;
use crate::session::SessionInfo;
use crate::state::AppState;
use crate::tenant::Tenant;
use hos_core::tenant::TenantContext;

/// Beacon endpoint.
pub const HIT_PATH: &str = "/hit";
/// Largest accepted beacon body.
const MAX_BODY: usize = 2048;
/// How long [`SiteTags`] are cached per company.
const TTL: Duration = Duration::from_secs(60);

/// Measurement switch (`true` when unset).
pub const ENABLED_KEY: &str = "traffic.enabled";
/// Google Tag Manager container (`GTM-…`) or GA4 measurement ID (`G-…`).
pub const GOOGLE_TAG_KEY: &str = "traffic.google_tag";
/// `google-site-verification` meta content.
pub const VERIFY_GOOGLE_KEY: &str = "seo.verify_google";
/// `msvalidate.01` (Bing) meta content.
pub const VERIFY_BING_KEY: &str = "seo.verify_bing";
/// `yandex-verification` meta content.
pub const VERIFY_YANDEX_KEY: &str = "seo.verify_yandex";
/// Address of the cookie policy linked from the consent banner.
pub const COOKIE_POLICY_KEY: &str = "traffic.cookie_policy_url";

/// Per-company measurement switch, Google tag and verification codes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteTags {
    /// First-party measurement is on.
    pub measure: bool,
    /// `GTM-…` / `G-…`, or empty.
    pub google_tag: String,
    /// Cookie policy address for the consent banner (a local path or an
    /// `https://` URL), or empty.
    pub cookie_policy: String,
    /// Google Search Console verification code.
    pub verify_google: String,
    /// Bing Webmaster Tools verification code.
    pub verify_bing: String,
    /// Yandex Webmaster verification code.
    pub verify_yandex: String,
    /// The website chat assistant is on (`crate::visitor_chat`).
    pub chat: bool,
    /// Its name and first message.
    pub chat_name: String,
    pub chat_greeting: String,
}

struct Entry {
    at: Instant,
    tags: Arc<SiteTags>,
}

fn cache() -> &'static RwLock<HashMap<TenantId, Entry>> {
    static CACHE: OnceLock<RwLock<HashMap<TenantId, Entry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Drops the cached tags of a company (after its settings were saved).
pub fn invalidate(tenant_id: TenantId) {
    cache()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&tenant_id);
}

/// A valid Google Tag Manager container ID or GA4 measurement ID.
pub fn valid_google_tag(id: &str) -> bool {
    let rest = id
        .strip_prefix("GTM-")
        .or_else(|| id.strip_prefix("G-"))
        .unwrap_or("");
    (4..=16).contains(&rest.len())
        && rest
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// A verification code as search engines issue them (letters, digits, `-`,
/// `_`, `=`); anything else is dropped so it cannot break out of the
/// attribute.
pub fn valid_verification(code: &str) -> bool {
    (8..=128).contains(&code.len())
        && code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '='))
}

/// Whether `url` may be linked from the consent banner: a local path or an
/// `https://` URL without characters that need escaping.
pub fn valid_policy_url(url: &str) -> bool {
    (url.starts_with('/') && !url.starts_with("//") || url.starts_with("https://"))
        && url.len() <= 300
        && url
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '"' | '<' | '>' | '\\' | '`'))
}

/// The company's tags (cached for [`TTL`]). A database error yields the
/// defaults: measurement on, no third-party tag.
pub async fn tags(state: &AppState, tenant: &TenantContext) -> Arc<SiteTags> {
    if let Some(e) = cache()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&tenant.id)
        && e.at.elapsed() < TTL
    {
        return e.tags.clone();
    }
    let mut out = SiteTags {
        measure: true,
        ..SiteTags::default()
    };
    let text = |v: &Value| v.as_str().map(str::trim).unwrap_or_default().to_owned();
    match platform::get_settings(&state.pool, tenant.id, "traffic.").await {
        Ok(map) => {
            if let Some(v) = map.get(ENABLED_KEY) {
                out.measure = v.as_bool().unwrap_or(true);
            }
            if let Some(id) = map.get(GOOGLE_TAG_KEY).map(text)
                && valid_google_tag(&id)
            {
                out.google_tag = id;
            }
            if let Some(url) = map.get(COOKIE_POLICY_KEY).map(text)
                && valid_policy_url(&url)
            {
                out.cookie_policy = url;
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "traffic settings unavailable");
            return Arc::new(out);
        }
    }
    if let Ok(map) = platform::get_settings(&state.pool, tenant.id, "seo.verify_").await {
        let code = |k: &str| {
            map.get(k)
                .map(text)
                .filter(|c| valid_verification(c))
                .unwrap_or_default()
        };
        out.verify_google = code(VERIFY_GOOGLE_KEY);
        out.verify_bing = code(VERIFY_BING_KEY);
        out.verify_yandex = code(VERIFY_YANDEX_KEY);
    }
    if let Ok(Some(v)) =
        platform::get_setting(&state.pool, tenant.id, crate::visitor_chat::SETTINGS_KEY).await
        && let Ok(c) = serde_json::from_value::<crate::visitor_chat::ChatSettings>(v)
    {
        out.chat = c.enabled;
        out.chat_name = c.name;
        out.chat_greeting = c.greeting;
    }
    let tags = Arc::new(out);
    let mut w = cache().write().unwrap_or_else(|e| e.into_inner());
    if w.len() > 10_000 {
        w.clear();
    }
    w.insert(
        tenant.id,
        Entry {
            at: Instant::now(),
            tags: tags.clone(),
        },
    );
    tags
}

/// Hosts the Google tag needs, added to `script-src` / `connect-src`.
const GOOGLE_SCRIPT_SRC: &str = "https://*.googletagmanager.com";
const GOOGLE_CONNECT_SRC: &str = "https://*.google-analytics.com https://*.analytics.google.com \
     https://*.googletagmanager.com https://*.g.doubleclick.net https://*.google.com \
     https://*.google.com.tr";

/// The Content-Security-Policy of a storefront page that loads the Google
/// tag.
pub fn google_csp(secure: bool) -> String {
    let mut csp = crate::middleware::CSP
        .replace(
            "script-src 'self'",
            &format!("script-src 'self' {GOOGLE_SCRIPT_SRC}"),
        )
        .replace(
            "connect-src 'self'",
            &format!("connect-src 'self' {GOOGLE_CONNECT_SRC}"),
        );
    if secure {
        csp.push_str("; upgrade-insecure-requests");
    }
    csp
}

/// Response side of the tenant middleware: an HTML storefront page of a
/// company with a Google tag gets [`google_csp`], unless the handler set a
/// policy of its own (payment pages, previews).
pub fn finish(state: &AppState, tags: &SiteTags, storefront: bool, mut res: Response) -> Response {
    if tags.google_tag.is_empty() || !storefront {
        return res;
    }
    let html = res
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/html"));
    if !html || res.headers().contains_key(CONTENT_SECURITY_POLICY) {
        return res;
    }
    if let Ok(v) = HeaderValue::from_str(&google_csp(state.web.secure)) {
        res.headers_mut().insert(CONTENT_SECURITY_POLICY, v);
    }
    res
}

// ---------------------------------------------------------------------------
// classification
// ---------------------------------------------------------------------------

/// Where a visit came from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Acquisition {
    /// `direct`, `organic`, `paid`, `ai`, `social`, `email`, `referral` or
    /// `campaign` (the `traffic_events.channel` values).
    pub channel: &'static str,
    /// Search engine / network name, referring host or `utm_source`.
    pub source: String,
    /// `utm_medium`.
    pub medium: String,
    /// `utm_campaign`.
    pub campaign: String,
}

/// `(host suffix or label, name)`.
const SEARCH_ENGINES: &[(&str, &str)] = &[
    ("google", "Google"),
    ("bing", "Bing"),
    ("yandex", "Yandex"),
    ("duckduckgo", "DuckDuckGo"),
    ("yahoo", "Yahoo"),
    ("baidu", "Baidu"),
    ("ecosia", "Ecosia"),
    ("startpage", "Startpage"),
    ("qwant", "Qwant"),
    ("naver", "Naver"),
    ("seznam", "Seznam"),
    ("search.brave", "Brave"),
    ("yaani", "Yaani"),
];

const AI_ASSISTANTS: &[(&str, &str)] = &[
    ("chatgpt.com", "ChatGPT"),
    ("chat.openai.com", "ChatGPT"),
    ("openai.com", "ChatGPT"),
    ("perplexity.ai", "Perplexity"),
    ("claude.ai", "Claude"),
    ("gemini.google.com", "Gemini"),
    ("copilot.microsoft.com", "Copilot"),
    ("copilot.com", "Copilot"),
    ("you.com", "You.com"),
    ("phind.com", "Phind"),
    ("poe.com", "Poe"),
    ("deepseek.com", "DeepSeek"),
    ("chat.mistral.ai", "Mistral"),
    ("meta.ai", "Meta AI"),
    ("grok.com", "Grok"),
    ("kagi.com", "Kagi"),
];

const SOCIAL: &[(&str, &str)] = &[
    ("facebook.com", "Facebook"),
    ("fb.com", "Facebook"),
    ("fb.me", "Facebook"),
    ("instagram.com", "Instagram"),
    ("twitter.com", "X"),
    ("x.com", "X"),
    ("t.co", "X"),
    ("linkedin.com", "LinkedIn"),
    ("lnkd.in", "LinkedIn"),
    ("youtube.com", "YouTube"),
    ("youtu.be", "YouTube"),
    ("tiktok.com", "TikTok"),
    ("pinterest.com", "Pinterest"),
    ("reddit.com", "Reddit"),
    ("whatsapp.com", "WhatsApp"),
    ("wa.me", "WhatsApp"),
    ("telegram.org", "Telegram"),
    ("t.me", "Telegram"),
    ("threads.net", "Threads"),
    ("threads.com", "Threads"),
    ("eksisozluk.com", "Ekşi Sözlük"),
    ("discord.com", "Discord"),
    ("bsky.app", "Bluesky"),
];

const MAIL_HOSTS: &[&str] = &[
    "mail.google.com",
    "outlook.live.com",
    "outlook.office.com",
    "outlook.office365.com",
    "mail.yahoo.com",
    "mail.yandex.com",
    "mail.yandex.com.tr",
    "mail.proton.me",
];

const PAID_MEDIUMS: &[&str] = &[
    "cpc",
    "ppc",
    "paid",
    "paidsearch",
    "paid_search",
    "paid-search",
    "paidsocial",
    "paid_social",
    "display",
    "banner",
    "cpm",
    "cpv",
    "ads",
    "adwords",
    "retargeting",
];

const CLICK_IDS: &[&str] = &["gclid", "gbraid", "wbraid", "msclkid", "yclid", "dclid"];

/// `host` is `domain` or one of its subdomains.
fn host_is(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// Search engines live on many country domains (`google.com.tr`,
/// `yandex.com.tr`, `tr.search.yahoo.com`): match the label.
fn search_engine(host: &str) -> Option<&'static str> {
    SEARCH_ENGINES.iter().find_map(|(label, name)| {
        let hit = host
            .split('.')
            .collect::<Vec<_>>()
            .windows(label.split('.').count())
            .any(|w| w.join(".") == *label);
        hit.then_some(*name)
    })
}

fn named(table: &[(&str, &'static str)], host: &str) -> Option<&'static str> {
    table
        .iter()
        .find_map(|(domain, name)| host_is(host, domain).then_some(*name))
}

/// Keeps printable text, lower-cased and cut to `max` characters.
fn clean(s: &str, max: usize) -> String {
    s.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>()
        .to_lowercase()
}

/// The host of a referrer URL, lower-cased, without `www.`.
fn referrer_host(referrer: &str) -> Option<String> {
    let url = url::Url::parse(referrer.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https" | "android-app") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    Some(host.strip_prefix("www.").unwrap_or(&host).to_owned())
}

/// Classifies a visit from the landing page's query string (`utm_*`, click
/// ids) and its referrer. `own_host` is the site itself: a referrer on it is
/// an internal navigation, not a source.
pub fn classify(referrer: &str, query: &str, own_host: &str) -> Acquisition {
    let mut utm_source = String::new();
    let mut medium = String::new();
    let mut campaign = String::new();
    let mut click_id = false;
    for (k, v) in url::form_urlencoded::parse(query.trim_start_matches('?').as_bytes()) {
        match k.as_ref() {
            "utm_source" => utm_source = clean(&v, 120),
            "utm_medium" => medium = clean(&v, 60),
            "utm_campaign" => campaign = clean(&v, 120),
            k if CLICK_IDS.contains(&k) && !v.is_empty() => click_id = true,
            _ => {}
        }
    }
    let own = own_host.to_ascii_lowercase();
    let own = own.strip_prefix("www.").unwrap_or(&own);
    let host = referrer_host(referrer).filter(|h| own.is_empty() || !host_is(h, own));
    let host = host.as_deref().unwrap_or("");
    let engine = search_engine(host);
    // An assistant can also announce itself with `utm_source=chatgpt.com`.
    let assistant = named(AI_ASSISTANTS, host).or_else(|| named(AI_ASSISTANTS, &utm_source));
    let social = named(SOCIAL, host);
    let label = |fallback: &str| {
        if utm_source.is_empty() {
            fallback.to_owned()
        } else {
            utm_source.clone()
        }
    };
    let (channel, source) = if click_id || PAID_MEDIUMS.contains(&medium.as_str()) {
        ("paid", label(engine.or(social).unwrap_or(host)))
    } else if let Some(name) = assistant {
        ("ai", name.to_owned())
    } else if matches!(medium.as_str(), "email" | "e-mail" | "newsletter" | "mail")
        || MAIL_HOSTS.contains(&host)
    {
        ("email", label(host))
    } else if let Some(name) = engine {
        ("organic", name.to_owned())
    } else if let Some(name) = social {
        ("social", name.to_owned())
    } else if !utm_source.is_empty() {
        ("campaign", utm_source.clone())
    } else if !host.is_empty() {
        ("referral", host.to_owned())
    } else {
        ("direct", String::new())
    };
    Acquisition {
        channel,
        source: source.chars().take(120).collect(),
        medium,
        campaign,
    }
}

/// Device class, browser and operating system family of a user agent.
pub fn client_of(ua: &str) -> (&'static str, &'static str, &'static str) {
    let has = |s: &str| ua.contains(s);
    let os = if has("Windows") {
        "Windows"
    } else if has("iPhone") || has("iPad") || has("iPod") {
        "iOS"
    } else if has("Android") {
        "Android"
    } else if has("CrOS") {
        "ChromeOS"
    } else if has("Mac OS X") || has("Macintosh") {
        "macOS"
    } else if has("Linux") {
        "Linux"
    } else {
        ""
    };
    let device = if has("iPad") || has("Tablet") || (has("Android") && !has("Mobile")) {
        "tablet"
    } else if has("Mobi") || has("iPhone") || has("iPod") || has("Android") {
        "mobile"
    } else {
        "desktop"
    };
    let browser = if has("Edg/") || has("EdgA/") || has("EdgiOS/") {
        "Edge"
    } else if has("OPR/") || has("Opera") {
        "Opera"
    } else if has("YaBrowser") {
        "Yandex"
    } else if has("SamsungBrowser") {
        "Samsung Internet"
    } else if has("Firefox/") || has("FxiOS/") {
        "Firefox"
    } else if has("Chrome/") || has("CriOS/") {
        "Chrome"
    } else if has("Safari/") {
        "Safari"
    } else {
        ""
    };
    (device, browser, os)
}

/// Crawlers, monitors, link previewers and scripted clients.
pub fn is_bot(ua: &str) -> bool {
    const MARKS: &[&str] = &[
        "bot",
        "crawl",
        "spider",
        "slurp",
        "headless",
        "lighthouse",
        "pagespeed",
        "pingdom",
        "uptime",
        "monitor",
        "preview",
        "curl/",
        "wget/",
        "python",
        "go-http",
        "java/",
        "okhttp",
        "scrapy",
        "facebookexternalhit",
        "whatsapp",
        "gptbot",
        "phantomjs",
        "httpclient",
        "axios",
        "node-fetch",
        "libwww",
    ];
    let ua = ua.to_ascii_lowercase();
    ua.len() < 20 || MARKS.iter().any(|m| ua.contains(m))
}

/// A named crawler: `(name, kind)` with kind `search` (search engines),
/// `ai` (AI assistants: their crawlers, search indexes and fetches made
/// for a user's question) or `other` (SEO tools, link previews). The first
/// match wins, so the more specific token of a vendor comes first.
pub fn crawler_of(ua: &str) -> Option<(&'static str, &'static str)> {
    const TABLE: &[(&str, &str, &str)] = &[
        ("oai-searchbot", "OAI-SearchBot", "ai"),
        ("chatgpt-user", "ChatGPT-User", "ai"),
        ("gptbot", "GPTBot", "ai"),
        ("claude-searchbot", "Claude-SearchBot", "ai"),
        ("claude-user", "Claude-User", "ai"),
        ("claudebot", "ClaudeBot", "ai"),
        ("anthropic-ai", "ClaudeBot", "ai"),
        ("perplexity-user", "Perplexity-User", "ai"),
        ("perplexitybot", "PerplexityBot", "ai"),
        ("google-cloudvertexbot", "Google-CloudVertexBot", "ai"),
        ("googleother", "GoogleOther", "ai"),
        ("mistralai-user", "MistralAI-User", "ai"),
        ("duckassistbot", "DuckAssistBot", "ai"),
        ("meta-externalagent", "Meta-ExternalAgent", "ai"),
        ("meta-externalfetcher", "Meta-ExternalFetcher", "ai"),
        ("amazonbot", "Amazonbot", "ai"),
        ("bytespider", "Bytespider", "ai"),
        ("ccbot", "CCBot", "ai"),
        ("cohere-ai", "Cohere", "ai"),
        ("youbot", "YouBot", "ai"),
        ("phindbot", "PhindBot", "ai"),
        ("googlebot", "Googlebot", "search"),
        ("google-inspectiontool", "Google-InspectionTool", "search"),
        ("adsbot-google", "AdsBot-Google", "search"),
        ("bingbot", "Bingbot", "search"),
        ("bingpreview", "BingPreview", "search"),
        ("yandex", "YandexBot", "search"),
        ("duckduckbot", "DuckDuckBot", "search"),
        ("applebot", "Applebot", "search"),
        ("baiduspider", "Baiduspider", "search"),
        ("petalbot", "PetalBot", "search"),
        ("seznambot", "SeznamBot", "search"),
        ("yahoo! slurp", "Yahoo Slurp", "search"),
        ("ahrefsbot", "AhrefsBot", "other"),
        ("semrushbot", "SemrushBot", "other"),
        ("mj12bot", "MJ12bot", "other"),
        ("dotbot", "DotBot", "other"),
        ("facebookexternalhit", "Facebook", "other"),
        ("twitterbot", "Twitterbot", "other"),
        ("linkedinbot", "LinkedInBot", "other"),
        ("whatsapp", "WhatsApp", "other"),
        ("telegrambot", "TelegramBot", "other"),
        ("slackbot", "Slackbot", "other"),
        ("discordbot", "Discordbot", "other"),
    ];
    let ua = ua.to_ascii_lowercase();
    TABLE
        .iter()
        .find(|(mark, ..)| ua.contains(mark))
        .map(|(_, name, kind)| (*name, *kind))
}

/// What the tenant middleware remembers of a request to count a crawler's
/// fetch once the response is known ([`count_crawler`]).
pub struct CrawlerVisit {
    name: &'static str,
    kind: &'static str,
    path: String,
}

/// `Some` for a `GET` of a storefront address by a named crawler.
pub fn crawler_visit(req: &Request, tags: &SiteTags) -> Option<CrawlerVisit> {
    if !tags.measure || req.method() != axum::http::Method::GET {
        return None;
    }
    let (name, kind) = crawler_of(header(req.headers(), "user-agent"))?;
    let path = clean_path(req.uri().path())?;
    // Style sheets, scripts, fonts and images say nothing about pages.
    if ["/static/", "/assets/", "/og/", "/medya/"]
        .iter()
        .any(|p| path.starts_with(p))
        || path == HIT_PATH
        || path.ends_with(".css")
        || path.ends_with(".js")
        || path.ends_with(".ico")
    {
        return None;
    }
    Some(CrawlerVisit { name, kind, path })
}

/// Counts the fetch when the response was a success; never delays or fails
/// the response.
pub fn count_crawler(
    state: &AppState,
    tenant: &TenantContext,
    visit: CrawlerVisit,
    res: &Response,
) {
    if !res.status().is_success() {
        return;
    }
    let pool = state.pool.clone();
    let tenant_id = tenant.id;
    let day = chrono::Utc::now()
        .with_timezone(&crate::i18n::parse_tz(&tenant.timezone))
        .date_naive();
    tokio::spawn(async move {
        if let Err(e) =
            traffic::record_crawler(&pool, tenant_id, day, visit.name, visit.kind, &visit.path)
                .await
        {
            tracing::debug!(error = %e, "crawler visit not counted");
        }
    });
}

/// The path to store: no query, no fragment, at most 300 characters; `None`
/// for anything that is not a storefront page.
pub fn clean_path(raw: &str) -> Option<String> {
    let path = raw.split(['?', '#']).next().unwrap_or("");
    if !path.starts_with('/') || path.starts_with("//") || path.chars().any(char::is_control) {
        return None;
    }
    let bare = crate::locale::split_locale_prefix(path).map_or(path, |(_, rest)| rest);
    if crate::locale::is_app_path(bare) {
        return None;
    }
    let mut out: String = path.chars().take(300).collect();
    if out.len() > 1 && out.ends_with('/') {
        out.pop();
    }
    Some(out)
}

/// The daily visitor hash (16 hex characters).
fn visitor_hash(
    state: &AppState,
    tenant_id: TenantId,
    day: chrono::NaiveDate,
    ip: &str,
    ua: &str,
) -> String {
    let message = format!("traffic-visitor|{tenant_id}|{day}|{ip}|{ua}");
    hos_core::crypto::hmac_sha256_hex(&state.cookie_key, message.as_bytes())
        .chars()
        .take(16)
        .collect()
}

/// The address a visitor is told apart by: IPv4 in full, IPv6 by its /64
/// (devices rotate the rest).
fn address_prefix(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::", s[0], s[1], s[2], s[3])
        }
    }
}

// ---------------------------------------------------------------------------
// beacon
// ---------------------------------------------------------------------------

/// Beacon body.
#[derive(Debug, Default, Deserialize)]
struct Hit {
    /// Path of the viewed page.
    #[serde(default)]
    p: String,
    /// Referrer of the visit's first page.
    #[serde(default)]
    r: String,
    /// Query string of the visit's first page.
    #[serde(default)]
    q: String,
    /// `1` on the first view of the visit.
    #[serde(default)]
    n: u8,
}

/// Routes of the measurement beacon.
pub fn routes() -> Router<AppState> {
    Router::new().route(HIT_PATH, post(hit))
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
}

/// `POST /hit`. Always `204`: the page must never notice a rejected beacon.
async fn hit(State(state): State<AppState>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let done = || StatusCode::NO_CONTENT.into_response();
    let Some(tenant) = parts.extensions.get::<Tenant>().cloned() else {
        return done();
    };
    let tags = tags(&state, &tenant).await;
    if !tags.measure {
        return done();
    }
    // Browsers label the request; another site cannot post page views here.
    let site = header(&parts.headers, "sec-fetch-site");
    if !site.is_empty() && site != "same-origin" {
        return done();
    }
    let own_host = crate::tenant::request_host(&parts.headers, &parts.uri);
    let own_host = own_host.split(':').next().unwrap_or_default().to_owned();
    let origin = header(&parts.headers, "origin");
    if !origin.is_empty()
        && url::Url::parse(origin)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .is_none_or(|h| !h.eq_ignore_ascii_case(&own_host))
    {
        return done();
    }
    if parts
        .extensions
        .get::<Arc<SessionInfo>>()
        .is_some_and(|s| matches!(s.principal, hos_auth::rbac::Principal::Staff { .. }))
    {
        return done();
    }
    let ua = header(&parts.headers, "user-agent").to_owned();
    if is_bot(&ua) {
        return done();
    }
    let ip = ClientIp::for_request(&parts, &state);
    if crate::state::check_rate(&state.limits.hit, &ip.key("hit")).is_err() {
        return done();
    }
    let Ok(bytes) = axum::body::to_bytes(body, MAX_BODY).await else {
        return done();
    };
    let Ok(hit) = serde_json::from_slice::<Hit>(&bytes) else {
        return done();
    };
    let Some(path) = clean_path(&hit.p) else {
        return done();
    };
    let acquisition = classify(&hit.r, &hit.q, &own_host);
    let (device, browser, os) = client_of(&ua);
    let locale =
        crate::locale::split_locale_prefix(&path).map_or(tenant.default_locale, |(l, _)| l);
    let day = chrono::Utc::now()
        .with_timezone(&crate::i18n::parse_tz(&tenant.timezone))
        .date_naive();
    // A country only from a proxy the operator trusts.
    let country = if state
        .web
        .forwarded_headers_trusted(crate::extract::peer_ip(&parts.extensions))
    {
        let c = header(&parts.headers, "cf-ipcountry").to_ascii_uppercase();
        if c.len() == 2 && c.chars().all(|ch| ch.is_ascii_uppercase()) && c != "XX" && c != "T1" {
            c
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    let visitor = visitor_hash(&state, tenant.id, day, &address_prefix(ip.real()), &ua);
    let event = NewEvent {
        day,
        visitor: &visitor,
        entry: hit.n == 1,
        path: &path,
        locale: locale.as_str(),
        channel: acquisition.channel,
        source: &acquisition.source,
        medium: &acquisition.medium,
        campaign: &acquisition.campaign,
        device,
        browser,
        os,
        country: &country,
    };
    if let Err(e) = traffic::insert_event(&state.pool, tenant.id, &event).await {
        tracing::warn!(error = %e, "storing a page view failed");
    }
    done()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(referrer: &str, query: &str) -> (&'static str, String) {
        let a = classify(referrer, query, "shop.example");
        (a.channel, a.source)
    }

    #[test]
    fn channels() {
        assert_eq!(ch("", ""), ("direct", String::new()));
        assert_eq!(ch("https://shop.example/x", ""), ("direct", String::new()));
        assert_eq!(
            ch("https://www.shop.example/x", ""),
            ("direct", String::new())
        );
        assert_eq!(
            ch("https://www.google.com.tr/", ""),
            ("organic", "Google".into())
        );
        assert_eq!(
            ch("https://tr.search.yahoo.com/", ""),
            ("organic", "Yahoo".into())
        );
        assert_eq!(
            ch("https://yandex.com.tr/search", ""),
            ("organic", "Yandex".into())
        );
        assert_eq!(
            ch("https://www.google.com/", "?gclid=abc"),
            ("paid", "Google".into())
        );
        assert_eq!(
            ch("", "utm_source=newsletter&utm_medium=email"),
            ("email", "newsletter".into())
        );
        assert_eq!(ch("https://chatgpt.com/", ""), ("ai", "ChatGPT".into()));
        assert_eq!(ch("", "utm_source=chatgpt.com"), ("ai", "ChatGPT".into()));
        assert_eq!(
            ch("https://gemini.google.com/", ""),
            ("ai", "Gemini".into())
        );
        assert_eq!(ch("https://t.co/abc", ""), ("social", "X".into()));
        assert_eq!(
            ch("https://l.instagram.com/", ""),
            ("social", "Instagram".into())
        );
        assert_eq!(
            ch("https://blog.other.dev/post", ""),
            ("referral", "blog.other.dev".into())
        );
        assert_eq!(
            ch("", "utm_source=partner&utm_campaign=Spring"),
            ("campaign", "partner".into())
        );
        assert_eq!(
            ch("https://notgoogle.example/", ""),
            ("referral", "notgoogle.example".into())
        );
        assert_eq!(ch("javascript:alert(1)", ""), ("direct", String::new()));
        assert_eq!(
            classify("", "utm_campaign=Spring%20Sale", "").campaign,
            "spring sale"
        );
    }

    #[test]
    fn clients() {
        let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1";
        assert_eq!(client_of(iphone), ("mobile", "Safari", "iOS"));
        let edge = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36 Edg/126.0";
        assert_eq!(client_of(edge), ("desktop", "Edge", "Windows"));
        let tablet = "Mozilla/5.0 (Linux; Android 14; SM-X710) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
        assert_eq!(client_of(tablet), ("tablet", "Chrome", "Android"));
        assert!(is_bot(
            "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)"
        ));
        assert!(is_bot("curl/8.4.0"));
        assert_eq!(
            crawler_of("Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)"),
            Some(("Googlebot", "search"))
        );
        assert_eq!(
            crawler_of(
                "Mozilla/5.0 AppleWebKit/537.36 (KHTML, like Gecko; compatible; GPTBot/1.2; +https://openai.com/gptbot)"
            ),
            Some(("GPTBot", "ai"))
        );
        assert_eq!(
            crawler_of("Mozilla/5.0 (compatible; ChatGPT-User/1.0; +https://openai.com/bot)"),
            Some(("ChatGPT-User", "ai"))
        );
        assert_eq!(crawler_of(iphone), None);
        assert_eq!(crawler_of("curl/8.4.0"), None);
        assert!(is_bot(""));
        assert!(!is_bot(iphone));
    }

    #[test]
    fn paths() {
        assert_eq!(clean_path("/vps?x=1#y").as_deref(), Some("/vps"));
        assert_eq!(clean_path("/en/vps/").as_deref(), Some("/en/vps"));
        assert_eq!(clean_path("/").as_deref(), Some("/"));
        assert_eq!(clean_path("/admin/clients"), None);
        assert_eq!(clean_path("/en/client/invoices"), None);
        assert_eq!(clean_path("//evil.example"), None);
        assert_eq!(clean_path("vps"), None);
    }

    #[test]
    fn tag_ids() {
        assert!(valid_google_tag("GTM-TS7FD39Q"));
        assert!(valid_google_tag("G-ABCDEF1234"));
        assert!(!valid_google_tag("GTM-abc"));
        assert!(!valid_google_tag("UA-1234-5"));
        assert!(!valid_google_tag("GTM-AB\"><script>"));
        assert!(valid_verification("abcDEF123_-xyz=="));
        assert!(!valid_verification("\"><script>"));
    }

    #[test]
    fn csp_keeps_the_rest() {
        let csp = google_csp(true);
        assert!(csp.contains("script-src 'self' https://*.googletagmanager.com;"));
        assert!(csp.contains("object-src 'none'"));
        assert!(csp.ends_with("upgrade-insecure-requests"));
        assert!(!csp.contains("unsafe-inline"));
    }
}
