//! Automatic blog: at the hours the owner picks, one blog post is written
//! with the company's own AI integration (its API key, its bill) and
//! published or left as a draft.
//!
//! Settings live in `tenant_settings`:
//!
//! * `blog.auto` — [`AutoBlogSettings`] (switch, hours, topic queue …),
//! * `blog.auto.state` — [`AutoBlogState`] (last slot handled, last outcome),
//! * `blog.auto.requested` — set by "write one now", consumed by the task.
//!
//! The `auto_blog` task runs every ten minutes and does nothing unless a
//! slot of today has just passed. A slot is marked handled *before* the
//! model is called, so a failing provider costs at most one call per slot.

use chrono::{DateTime, NaiveDateTime, NaiveTime, Utc};
use chrono_tz::Tz;
use hos_core::CoreError;
use hos_core::ids::TenantId;
use hos_db::enums::{ContentStatus, SeoEntityType};
use hos_db::page::Page;
use hos_db::repo::content::{self, BlogPostInput};
use hos_db::repo::seo::{self, SeoMetaInput, SeoTarget};
use hos_db::repo::{catalog, platform};
use hos_seo::ai_tasks::{AiTasks, BlogBrief, Fact, LinkRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::notify::StaffText;
use crate::{Billing, BillingResult};

const SETTINGS_KEY: &str = "blog.auto";
const STATE_KEY: &str = "blog.auto.state";
const REQUESTED_KEY: &str = "blog.auto.requested";

/// Most posts a day.
pub const MAX_TIMES: usize = 6;
/// Most topics kept in the queue.
pub const MAX_TOPICS: usize = 200;
/// Allowed target length (words).
pub const WORDS: std::ops::RangeInclusive<u32> = 400..=3000;

/// `blog.auto`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoBlogSettings {
    /// Write at the hours in `times`.
    pub enabled: bool,
    /// Local hours, `HH:MM`, sorted.
    pub times: Vec<String>,
    /// Publish at once (`false` = leave a draft for review).
    pub publish: bool,
    /// Target length in words.
    pub words: u32,
    /// Category of a post whose topic line names none.
    pub category: String,
    /// Who the posts are written for (optional).
    pub audience: String,
    /// Topics to write next, first one first. A line may be
    /// `Category | Topic`. Empty = the model picks a topic itself.
    pub topics: Vec<String>,
}

impl Default for AutoBlogSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            times: vec!["09:30".into(), "16:30".into()],
            publish: true,
            words: 1400,
            category: String::new(),
            audience: String::new(),
            topics: Vec::new(),
        }
    }
}

/// `blog.auto.state`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoBlogState {
    /// Last slot handled, `YYYY-MM-DD HH:MM` (local time).
    pub slot: String,
    /// When the last post was attempted (RFC 3339; empty = never).
    pub at: String,
    /// Whether that attempt produced a post.
    pub ok: bool,
    /// Error of a failed attempt.
    pub message: String,
    /// Title and slug of the post written.
    pub title: String,
    pub slug: String,
    /// Model and tokens of the last attempt.
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// What the settings page shows.
#[derive(Debug, Clone)]
pub struct AutoBlogStatus {
    pub settings: AutoBlogSettings,
    pub state: AutoBlogState,
    /// An AI integration (or the server's own key) is available.
    pub ai_configured: bool,
}

/// Parses `09:30, 16:30` (commas, spaces or new lines) into sorted, distinct
/// `HH:MM` strings. `None`: a value is not a time, or there are none / too
/// many.
pub fn parse_times(text: &str) -> Option<Vec<String>> {
    let mut out: Vec<NaiveTime> = Vec::new();
    for part in text
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .filter(|p| !p.is_empty())
    {
        let t = NaiveTime::parse_from_str(&part.replace('.', ":"), "%H:%M").ok()?;
        if !out.contains(&t) {
            out.push(t);
        }
    }
    if out.is_empty() || out.len() > MAX_TIMES {
        return None;
    }
    out.sort();
    Some(out.iter().map(|t| t.format("%H:%M").to_string()).collect())
}

/// Topic lines of a textarea: trimmed, non-empty, at most [`MAX_TOPICS`].
pub fn parse_topics(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .map(|l| l.chars().take(300).collect())
        .take(MAX_TOPICS)
        .collect()
}

fn slot_key(at: NaiveDateTime) -> String {
    at.format("%Y-%m-%d %H:%M").to_string()
}

/// The latest slot of today that has passed and is newer than `last`.
pub fn due_slot(times: &[String], now_local: NaiveDateTime, last: &str) -> Option<String> {
    times
        .iter()
        .filter_map(|t| NaiveTime::parse_from_str(t, "%H:%M").ok())
        .map(|t| now_local.date().and_time(t))
        .filter(|at| *at <= now_local)
        .max()
        .map(slot_key)
        .filter(|key| key.as_str() > last)
}

/// `Category | Topic` → (category, topic).
fn split_topic(line: &str) -> (Option<String>, String) {
    match line.split_once('|') {
        Some((c, t)) if !c.trim().is_empty() && !t.trim().is_empty() => {
            (Some(c.trim().to_owned()), t.trim().to_owned())
        }
        _ => (None, line.trim().to_owned()),
    }
}

impl Billing {
    fn local_now(&self, timezone: &str, now: DateTime<Utc>) -> NaiveDateTime {
        let tz: Tz = timezone.parse().unwrap_or(chrono_tz::UTC);
        now.with_timezone(&tz).naive_local()
    }

    /// Settings, last outcome and whether an AI provider exists.
    pub async fn auto_blog_status(&self, tenant_id: TenantId) -> BillingResult<AutoBlogStatus> {
        let pool = self.pool();
        let settings = platform::get_setting(pool, tenant_id, SETTINGS_KEY)
            .await?
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let state = platform::get_setting(pool, tenant_id, STATE_KEY)
            .await?
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let ai_configured = self.registry().ai(tenant_id).await?.is_some();
        Ok(AutoBlogStatus {
            settings,
            state,
            ai_configured,
        })
    }

    /// Stores the settings. Switching the writer on never writes for an hour
    /// that has already passed today.
    pub async fn auto_blog_save(
        &self,
        tenant_id: TenantId,
        settings: &AutoBlogSettings,
    ) -> BillingResult<()> {
        let pool = self.pool();
        let before = self.auto_blog_status(tenant_id).await?;
        platform::set_setting(pool, tenant_id, SETTINGS_KEY, &json!(settings)).await?;
        if settings.enabled && (!before.settings.enabled || before.settings.times != settings.times)
        {
            let tz = self.tenant(tenant_id).await?.timezone;
            let mut state = before.state;
            state.slot = slot_key(self.local_now(&tz, Utc::now()));
            platform::set_setting(pool, tenant_id, STATE_KEY, &json!(state)).await?;
        }
        Ok(())
    }

    /// Asks the next task run to write one post now.
    pub async fn auto_blog_request(&self, tenant_id: TenantId) -> BillingResult<()> {
        if self.registry().ai(tenant_id).await?.is_none() {
            return Err(CoreError::Validation(
                "no AI integration is configured".into(),
            ));
        }
        platform::set_setting(self.pool(), tenant_id, REQUESTED_KEY, &json!(true)).await?;
        Ok(())
    }

    /// The `auto_blog` task: writes one post when a slot is due (or one was
    /// asked for). A failure is stored in the state and reported to the
    /// staff; it is not an error of the task.
    pub async fn auto_blog(&self, tenant_id: TenantId) -> BillingResult<Value> {
        let pool = self.pool();
        let status = self.auto_blog_status(tenant_id).await?;
        let requested = platform::delete_setting(pool, tenant_id, REQUESTED_KEY).await?;
        let tenant = self.tenant(tenant_id).await?;
        let now = Utc::now();
        let slot = if status.settings.enabled {
            due_slot(
                &status.settings.times,
                self.local_now(&tenant.timezone, now),
                &status.state.slot,
            )
        } else {
            None
        };
        if slot.is_none() && !requested {
            return Ok(json!({"ran": false}));
        }
        // The slot is spent whatever happens next.
        let mut state = AutoBlogState {
            slot: slot.unwrap_or_else(|| status.state.slot.clone()),
            at: now.to_rfc3339(),
            ..AutoBlogState::default()
        };
        platform::set_setting(pool, tenant_id, STATE_KEY, &json!(state)).await?;

        let outcome = self.auto_blog_write(tenant_id, &status.settings).await;
        match &outcome {
            Ok(w) => {
                state.ok = true;
                state.title.clone_from(&w.title);
                state.slug.clone_from(&w.slug);
                state.model.clone_from(&w.model);
                state.input_tokens = w.input_tokens;
                state.output_tokens = w.output_tokens;
            }
            Err(e) => state.message = e.to_string().chars().take(400).collect(),
        }
        platform::set_setting(pool, tenant_id, STATE_KEY, &json!(state)).await?;
        if let Err(e) = &outcome {
            tracing::warn!(%tenant_id, error = %e, "automatic blog post failed");
            let mut conn = pool.acquire().await?;
            self.notify_staff(
                &mut conn,
                tenant_id,
                "auto_blog.failed",
                &StaffText::new(
                    "Otomatik blog yazısı yazılamadı",
                    "The automatic blog post could not be written",
                ),
                Some(&StaffText::same(state.message.clone())),
                Some("/admin/settings/auto-blog"),
                &json!({}),
            )
            .await?;
        }
        Ok(json!({"ran": true, "ok": state.ok, "slug": state.slug}))
    }

    async fn auto_blog_write(
        &self,
        tenant_id: TenantId,
        settings: &AutoBlogSettings,
    ) -> BillingResult<Written> {
        let pool = self.pool();
        let Some((_, provider)) = self.registry().ai(tenant_id).await? else {
            return Err(CoreError::Validation(
                "no AI integration is configured".into(),
            ));
        };
        let tenant = self.tenant(tenant_id).await?;
        let brand = tenant.display_name().to_owned();
        let origin = self.tenant_url(tenant_id).await?;
        let origin = origin.trim_end_matches('/');
        let groups = catalog::list_product_groups(pool, tenant_id, false).await?;
        let recent = content::list_blog_posts(
            pool,
            tenant_id,
            None,
            Page {
                limit: 80,
                offset: 0,
            },
        )
        .await?;

        let queued = settings.topics.first().map(|l| split_topic(l));
        let (category, topic) = match &queued {
            Some((c, t)) => (c.clone(), t.clone()),
            None => {
                let services: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
                let taken: Vec<&str> = recent.items.iter().map(|p| p.title.as_str()).collect();
                (
                    None,
                    format!(
                        "Pick one new, specific and practical subject yourself for the blog of a hosting \
                         and data-centre company. Rotate between: servers and operating systems \
                         (Linux, Windows), security, cloud and infrastructure, business software \
                         on servers, and running AI models on your own or rented servers (GPU, \
                         memory, privacy). Do not report news or version announcements you cannot \
                         verify; write lasting guides. Where it fits, relate it to these services: \
                         {}. It must not repeat any \
                         of these existing posts: {}.",
                        services.join(", "),
                        if taken.is_empty() {
                            "(none yet)".to_owned()
                        } else {
                            taken.join("; ")
                        }
                    ),
                )
            }
        };

        let mut links: Vec<LinkRef> = groups
            .iter()
            .map(|g| LinkRef {
                title: g.name.clone(),
                url: format!("{origin}/{}", g.slug),
            })
            .collect();
        links.push(LinkRef {
            title: "Contact".into(),
            url: format!("{origin}/contact"),
        });
        let mut facts = vec![
            Fact::new("Company", brand.clone()),
            Fact::new("Website", origin.to_owned()),
        ];
        for g in &groups {
            if let Some(t) = g.tagline.as_deref().filter(|t| !t.trim().is_empty()) {
                facts.push(Fact::new(format!("Service: {}", g.name), t.to_owned()));
            }
        }
        facts.push(Fact::new(
            "Rules",
            "Never state prices, discounts, guarantees or technical figures about the company \
             that are not listed here; link to the service page instead. Close with a short \
             frequently asked questions section.",
        ));
        let brief = BlogBrief {
            topic,
            audience: Some(settings.audience.clone()).filter(|a| !a.trim().is_empty()),
            facts,
            target_words: Some(settings.words.clamp(*WORDS.start(), *WORDS.end())),
            brand: Some(brand.clone()),
            links,
            ..BlogBrief::default()
        };
        let out = AiTasks::new(provider)
            .generate_blog_post(&brief, None, tenant.default_locale)
            .await
            .map_err(|e| CoreError::Validation(e.to_string()))?;
        let post = out.value;

        // A slug already taken gets a numeric suffix.
        let base = if post.slug.trim().is_empty() {
            format!("yazi-{}", Utc::now().format("%Y%m%d-%H%M"))
        } else {
            post.slug.clone()
        };
        let mut slug = base.clone();
        let mut n = 1;
        while content::blog_slug_taken(pool, tenant_id, tenant.default_locale, &slug).await? {
            n += 1;
            slug = format!("{base}-{n}");
        }

        let category = category
            .or_else(|| Some(settings.category.trim().to_owned()).filter(|c| !c.is_empty()));
        let row = content::create_blog_post(
            pool,
            tenant_id,
            &BlogPostInput {
                slug: slug.clone(),
                locale: tenant.default_locale,
                translation_group_id: None,
                title: post.title.clone(),
                excerpt: Some(post.excerpt.clone()).filter(|e| !e.trim().is_empty()),
                body: post.body_markdown.clone(),
                cover_image_url: None,
                category,
                tags: Vec::new(),
                status: if settings.publish {
                    ContentStatus::Published
                } else {
                    ContentStatus::Draft
                },
                published_at: settings.publish.then(Utc::now),
                reading_minutes: None,
                author_id: None,
                author_name: Some(brand),
            },
        )
        .await?;
        if !post.meta.description.trim().is_empty() {
            seo::upsert_seo_meta(
                pool,
                tenant_id,
                &SeoTarget::Entity(SeoEntityType::BlogPost, row.id.into_uuid()),
                tenant.default_locale,
                &SeoMetaInput {
                    description: Some(post.meta.description.clone()),
                    ..SeoMetaInput::default()
                },
            )
            .await?;
        }
        // The topic is used up only once its post exists.
        if queued.is_some() {
            let mut next = settings.clone();
            next.topics.remove(0);
            platform::set_setting(pool, tenant_id, SETTINGS_KEY, &json!(next)).await?;
        }
        Ok(Written {
            title: post.title,
            slug,
            model: out.model,
            input_tokens: out.usage.input_tokens,
            output_tokens: out.usage.output_tokens,
        })
    }
}

struct Written {
    title: String,
    slug: String,
    model: String,
    input_tokens: u64,
    output_tokens: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 25)
            .unwrap()
            .and_hms_opt(h, m, 0)
            .unwrap()
    }

    #[test]
    fn times_are_parsed_sorted_and_limited() {
        assert_eq!(
            parse_times("16:30, 9:30\n16.30").unwrap(),
            vec!["09:30", "16:30"]
        );
        assert!(parse_times("").is_none());
        assert!(parse_times("25:00").is_none());
        assert!(parse_times("1:00 2:00 3:00 4:00 5:00 6:00 7:00").is_none());
    }

    #[test]
    fn a_slot_is_due_once() {
        let times = vec!["09:30".to_owned(), "16:30".to_owned()];
        assert_eq!(due_slot(&times, at(9, 29), ""), None);
        assert_eq!(
            due_slot(&times, at(9, 31), "").as_deref(),
            Some("2026-12-25 09:30")
        );
        assert_eq!(due_slot(&times, at(12, 0), "2026-12-25 09:30"), None);
        assert_eq!(
            due_slot(&times, at(16, 40), "2026-12-25 09:30").as_deref(),
            Some("2026-12-25 16:30")
        );
        // Switched on at 17:00: nothing is owed for today.
        assert_eq!(due_slot(&times, at(17, 5), "2026-12-25 17:00"), None);
        // Yesterday's last slot does not block today's first.
        assert_eq!(
            due_slot(&times, at(9, 35), "2026-12-24 16:30").as_deref(),
            Some("2026-12-25 09:30")
        );
    }

    #[test]
    fn topic_lines_may_name_a_category() {
        assert_eq!(
            split_topic("Güvenlik | SSL nedir?"),
            (Some("Güvenlik".into()), "SSL nedir?".into())
        );
        assert_eq!(split_topic("SSL nedir?"), (None, "SSL nedir?".into()));
        assert_eq!(parse_topics("  a  b \n\n c "), vec!["a b", "c"]);
    }
}
