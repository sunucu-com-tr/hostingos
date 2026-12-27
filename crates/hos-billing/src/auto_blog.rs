//! Automatic blog and knowledge base: at the hours the owner picks, one
//! blog post (and, with its own switch and hours, one knowledge-base
//! article) is written with the company's own AI integration (its API key,
//! its bill) and published or left as a draft. With `translate` on, the
//! text is also written in the other language.
//!
//! Settings live in `tenant_settings`:
//!
//! * `blog.auto` — [`AutoBlogSettings`] (switch, hours, topic queue …),
//! * `blog.auto.state` / `kb.auto.state` — [`AutoBlogState`] (last slot
//!   handled, last outcome),
//! * `blog.auto.requested` / `kb.auto.requested` — set by "write one now",
//!   consumed by the task.
//!
//! The `auto_blog` task runs every ten minutes and does nothing unless a
//! slot of today has just passed. A slot is marked handled *before* the
//! model is called, so a failing provider costs at most one call per slot.

use chrono::{DateTime, NaiveDateTime, NaiveTime, Utc};
use chrono_tz::Tz;
use hos_core::CoreError;
use hos_core::domain::Locale;
use hos_core::ids::TenantId;
use hos_db::enums::{ContentStatus, KbArticleKind, SeoEntityType};
use hos_db::page::Page;
use hos_db::repo::content::{self, BlogPostInput, ContentTable, KbArticleInput};
use hos_db::repo::seo::{self, SeoMetaInput, SeoTarget};
use hos_db::repo::{catalog, platform};
use hos_seo::ai_tasks::{AiTasks, BlogBrief, ContentFormat, Fact, KbBrief, LinkRef};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::notify::StaffText;
use crate::{Billing, BillingResult};

const SETTINGS_KEY: &str = "blog.auto";
const STATE_KEY: &str = "blog.auto.state";
const REQUESTED_KEY: &str = "blog.auto.requested";
const KB_STATE_KEY: &str = "kb.auto.state";
const KB_REQUESTED_KEY: &str = "kb.auto.requested";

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
    /// Also write each text in the other language (same status).
    pub translate: bool,
    /// Write knowledge-base articles at the hours in `kb_times`.
    pub kb_enabled: bool,
    /// Local hours of the knowledge-base articles, `HH:MM`, sorted.
    pub kb_times: Vec<String>,
    /// Publish an article at once (`false` = leave a draft for review).
    pub kb_publish: bool,
    /// Articles to write next (`Category | Question`). Empty = the model
    /// picks a common problem itself.
    pub kb_topics: Vec<String>,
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
            translate: true,
            kb_enabled: false,
            kb_times: vec!["10:00".into(), "14:00".into(), "18:00".into()],
            kb_publish: false,
            kb_topics: Vec::new(),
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
    /// Last outcome of the knowledge-base writer.
    pub kb_state: AutoBlogState,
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

/// `# Title` + body of a translated text → (title, body); no heading →
/// empty title.
fn split_title(text: &str) -> (String, String) {
    let text = text.trim();
    match text.strip_prefix("# ") {
        Some(rest) => {
            let (title, body) = rest.split_once('\n').unwrap_or((rest, ""));
            (title.trim().to_owned(), body.trim().to_owned())
        }
        None => (String::new(), text.to_owned()),
    }
}

fn other_locale(locale: Locale) -> Locale {
    if locale == Locale::En {
        Locale::Tr
    } else {
        Locale::En
    }
}

/// Which text the task writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Writer {
    Blog,
    Kb,
}

impl Writer {
    fn state_key(self) -> &'static str {
        match self {
            Self::Blog => STATE_KEY,
            Self::Kb => KB_STATE_KEY,
        }
    }

    fn requested_key(self) -> &'static str {
        match self {
            Self::Blog => REQUESTED_KEY,
            Self::Kb => KB_REQUESTED_KEY,
        }
    }
}

/// Outcome of one writer in a task run.
#[derive(Debug, Default)]
struct Ran {
    ran: bool,
    ok: bool,
    slug: String,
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
        let kb_state = platform::get_setting(pool, tenant_id, KB_STATE_KEY)
            .await?
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let ai_configured = self.registry().ai(tenant_id).await?.is_some();
        Ok(AutoBlogStatus {
            settings,
            state,
            kb_state,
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
        if settings.kb_enabled
            && (!before.settings.kb_enabled || before.settings.kb_times != settings.kb_times)
        {
            let tz = self.tenant(tenant_id).await?.timezone;
            let mut state = before.kb_state;
            state.slot = slot_key(self.local_now(&tz, Utc::now()));
            platform::set_setting(pool, tenant_id, KB_STATE_KEY, &json!(state)).await?;
        }
        Ok(())
    }

    /// Asks the next task run to write one knowledge-base article now.
    pub async fn auto_kb_request(&self, tenant_id: TenantId) -> BillingResult<()> {
        if self.registry().ai(tenant_id).await?.is_none() {
            return Err(CoreError::Validation(
                "no AI integration is configured".into(),
            ));
        }
        platform::set_setting(self.pool(), tenant_id, KB_REQUESTED_KEY, &json!(true)).await?;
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

    /// The `auto_blog` task: writes one post and one knowledge-base article
    /// when their slot is due (or one was asked for). A failure is stored
    /// in the state and reported to the staff; it is not an error of the
    /// task.
    pub async fn auto_blog(&self, tenant_id: TenantId) -> BillingResult<Value> {
        let blog = self.auto_run(tenant_id, Writer::Blog).await?;
        let kb = self.auto_run(tenant_id, Writer::Kb).await?;
        Ok(json!({
            "ran": blog.ran || kb.ran,
            "ok": blog.ok,
            "slug": blog.slug,
            "kb": {"ran": kb.ran, "ok": kb.ok, "slug": kb.slug},
        }))
    }

    async fn auto_run(&self, tenant_id: TenantId, writer: Writer) -> BillingResult<Ran> {
        let pool = self.pool();
        // Read again for each writer: the one before may have used a topic.
        let status = self.auto_blog_status(tenant_id).await?;
        let requested = platform::delete_setting(pool, tenant_id, writer.requested_key()).await?;
        let tenant = self.tenant(tenant_id).await?;
        let now = Utc::now();
        let (enabled, times, last) = match writer {
            Writer::Blog => (
                status.settings.enabled,
                &status.settings.times,
                &status.state,
            ),
            Writer::Kb => (
                status.settings.kb_enabled,
                &status.settings.kb_times,
                &status.kb_state,
            ),
        };
        let slot = if enabled {
            due_slot(times, self.local_now(&tenant.timezone, now), &last.slot)
        } else {
            None
        };
        if slot.is_none() && !requested {
            return Ok(Ran::default());
        }
        // The slot is spent whatever happens next.
        let mut state = AutoBlogState {
            slot: slot.unwrap_or_else(|| last.slot.clone()),
            at: now.to_rfc3339(),
            ..AutoBlogState::default()
        };
        platform::set_setting(pool, tenant_id, writer.state_key(), &json!(state)).await?;

        let outcome = match writer {
            Writer::Blog => self.auto_blog_write(tenant_id, &status.settings).await,
            Writer::Kb => self.auto_kb_write(tenant_id, &status.settings).await,
        };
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
        platform::set_setting(pool, tenant_id, writer.state_key(), &json!(state)).await?;
        if let Err(e) = &outcome {
            tracing::warn!(%tenant_id, ?writer, error = %e, "automatic writing failed");
            let text = match writer {
                Writer::Blog => StaffText::new(
                    "Otomatik blog yazısı yazılamadı",
                    "The automatic blog post could not be written",
                ),
                Writer::Kb => StaffText::new(
                    "Otomatik bilgi bankası makalesi yazılamadı",
                    "The automatic knowledge-base article could not be written",
                ),
            };
            let mut conn = pool.acquire().await?;
            self.notify_staff(
                &mut conn,
                tenant_id,
                "auto_blog.failed",
                &text,
                Some(&StaffText::same(state.message.clone())),
                Some("/admin/settings/auto-blog"),
                &json!({}),
            )
            .await?;
        }
        Ok(Ran {
            ran: true,
            ok: state.ok,
            slug: state.slug,
        })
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
             frequently asked questions section. Write the excerpt as two short sentences, 18 to \
             28 words in total. In the body, write short, plain sentences: about 11 words on \
             average and never more than 20; split longer ones instead of joining clauses. Define the two main terms in a sentence each, shaped as \"X is a \
             ...\" (in Turkish \"X, ... bir ...dir.\"), and give at least three concrete \
             facts with a number, a unit or a year.",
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
        let tasks = AiTasks::new(provider);
        let out = tasks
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
                author_name: Some(brand.clone()),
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
        let mut written = Written {
            title: post.title.clone(),
            slug: slug.clone(),
            model: out.model,
            input_tokens: out.usage.input_tokens,
            output_tokens: out.usage.output_tokens,
        };
        // The other language: a failed translation leaves the post as it is.
        if settings.translate {
            let to = other_locale(tenant.default_locale);
            let source = format!("# {}\n\n{}", post.title, post.body_markdown);
            match tasks
                .translate(&source, ContentFormat::Markdown, tenant.default_locale, to)
                .await
            {
                Ok(t) => {
                    written.input_tokens += t.usage.input_tokens;
                    written.output_tokens += t.usage.output_tokens;
                    let (title, body) = split_title(&t.value);
                    // The summary shown on the listing; without it the
                    // translated post simply has none.
                    let excerpt = if post.excerpt.trim().is_empty() {
                        None
                    } else {
                        tasks
                            .translate(
                                post.excerpt.trim(),
                                ContentFormat::Text,
                                tenant.default_locale,
                                to,
                            )
                            .await
                            .ok()
                            .map(|e| e.value.trim().to_owned())
                            .filter(|e| !e.is_empty())
                    };
                    let mut translated_slug = slug.clone();
                    let mut n = 1;
                    while content::blog_slug_taken(pool, tenant_id, to, &translated_slug).await? {
                        n += 1;
                        translated_slug = format!("{slug}-{n}");
                    }
                    content::create_blog_post(
                        pool,
                        tenant_id,
                        &BlogPostInput {
                            slug: translated_slug,
                            locale: to,
                            translation_group_id: Some(row.translation_group_id),
                            title: if title.is_empty() {
                                post.title.clone()
                            } else {
                                title
                            },
                            excerpt,
                            body,
                            cover_image_url: None,
                            category: None,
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
                }
                Err(e) => {
                    tracing::warn!(%tenant_id, error = %e, "automatic blog translation failed");
                }
            }
        }
        Ok(written)
    }

    async fn auto_kb_write(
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
        let locale = tenant.default_locale;
        let brand = tenant.display_name().to_owned();
        let origin = self.tenant_url(tenant_id).await?;
        let origin = origin.trim_end_matches('/');
        let categories = content::kb_categories(pool, tenant_id, locale).await?;
        let taken = content::kb_article_titles(pool, tenant_id, locale, 300).await?;

        // The category: the one the topic line names, else the visible one
        // with the fewest articles (so the sections grow evenly).
        let queued = settings.kb_topics.first().map(|l| split_topic(l));
        let named = queued
            .as_ref()
            .and_then(|(c, _)| c.as_deref())
            .and_then(|name| {
                categories
                    .iter()
                    .find(|c| c.category.name.to_lowercase() == name.to_lowercase())
            });
        let category = named
            .or_else(|| {
                categories
                    .iter()
                    .filter(|c| c.article_count > 0)
                    .min_by_key(|c| c.article_count)
            })
            .or_else(|| categories.first());
        let category_id = category.map(|c| c.category.id);
        let area = category.map(|c| c.category.name.clone());
        let question = match &queued {
            Some((_, t)) => t.clone(),
            None => format!(
                "Pick one specific problem or task yourself that people often search for and \
                 that server and hosting customers run into{} (an error and its fix, a setup, \
                 a configuration or a security step), and write its step-by-step solution. It \
                 must not repeat any of these existing articles: {}.",
                area.as_deref()
                    .map(|a| format!(" in the area \"{a}\""))
                    .unwrap_or_default(),
                if taken.is_empty() {
                    "(none yet)".to_owned()
                } else {
                    taken.join("; ")
                }
            ),
        };
        let facts = vec![
            Fact::new("Company", brand.clone()),
            Fact::new("Website", origin.to_owned()),
            Fact::new(
                "Rules",
                "Use only commands, paths and menu names you are sure about, and name the \
                 versions the steps apply to. Put a clear warning before any step that can cut \
                 access to the server or delete data. Open with a short paragraph that answers \
                 the question directly, use question-style headings where natural, and close \
                 with a short frequently asked questions section. In the first paragraphs define \
                 the two main terms in one plain sentence each (\"X is a ... that ...\"; in \
                 Turkish \"X, ... bir ...dir.\"), and give at least three concrete \
                 facts you are sure about (a default port, a version with its year, a duration, \
                 a size). Mention the company once in the text. Never state prices, \
                 guarantees or technical figures about the company.",
            ),
        ];
        let brief = KbBrief {
            question,
            product: area,
            facts,
            notes: None,
            links: vec![LinkRef {
                title: "Contact".into(),
                url: format!("{origin}/contact"),
            }],
        };
        let tasks = AiTasks::new(provider);
        let out = tasks
            .generate_kb_article(&brief, locale)
            .await
            .map_err(|e| CoreError::Validation(e.to_string()))?;
        let post = out.value;

        // A slug already taken gets a numeric suffix.
        let base = if post.slug.trim().is_empty() {
            format!("makale-{}", Utc::now().format("%Y%m%d-%H%M"))
        } else {
            post.slug.clone()
        };
        let mut slug = base.clone();
        let mut n = 1;
        while content::content_by_slug(
            pool,
            tenant_id,
            ContentTable::KbArticles,
            locale,
            &slug,
            None,
        )
        .await?
        .is_some()
        {
            n += 1;
            slug = format!("{base}-{n}");
        }

        let description = post.meta.description.trim().to_owned();
        let excerpt = if description.is_empty() {
            post.summary.chars().take(300).collect::<String>()
        } else {
            description.clone()
        };
        let row = content::create_kb_article(
            pool,
            tenant_id,
            &KbArticleInput {
                category_id,
                kind: KbArticleKind::Article,
                slug: slug.clone(),
                locale,
                translation_group_id: None,
                title: post.title.clone(),
                excerpt: Some(excerpt).filter(|e| !e.trim().is_empty()),
                body: post.body_markdown.clone(),
                status: if settings.kb_publish {
                    ContentStatus::Published
                } else {
                    ContentStatus::Draft
                },
                published_at: settings.kb_publish.then(Utc::now),
                tags: Vec::new(),
                is_featured: false,
                sort_order: 0,
                author_id: None,
            },
        )
        .await?;
        if !description.is_empty() {
            // The brand goes into the title only while it stays short.
            let title = format!("{} | {brand}", post.meta.title.trim());
            seo::upsert_seo_meta(
                pool,
                tenant_id,
                &SeoTarget::Entity(SeoEntityType::KbArticle, row.id.into_uuid()),
                locale,
                &SeoMetaInput {
                    title: Some(title)
                        .filter(|t| !post.meta.title.trim().is_empty() && t.chars().count() <= 60),
                    description: Some(description),
                    ..SeoMetaInput::default()
                },
            )
            .await?;
        }
        // The topic is used up only once its article exists.
        if queued.is_some() {
            let mut next = settings.clone();
            next.kb_topics.remove(0);
            platform::set_setting(pool, tenant_id, SETTINGS_KEY, &json!(next)).await?;
        }
        let mut written = Written {
            title: post.title.clone(),
            slug: slug.clone(),
            model: out.model,
            input_tokens: out.usage.input_tokens,
            output_tokens: out.usage.output_tokens,
        };
        // The other language: a failed translation leaves the article as it is.
        if settings.translate {
            let to = other_locale(locale);
            let source = format!("# {}\n\n{}", post.title, post.body_markdown);
            match tasks
                .translate(&source, ContentFormat::Markdown, locale, to)
                .await
            {
                Ok(t) => {
                    written.input_tokens += t.usage.input_tokens;
                    written.output_tokens += t.usage.output_tokens;
                    let (title, body) = split_title(&t.value);
                    let mut translated_slug = slug.clone();
                    let mut n = 1;
                    while content::content_by_slug(
                        pool,
                        tenant_id,
                        ContentTable::KbArticles,
                        to,
                        &translated_slug,
                        None,
                    )
                    .await?
                    .is_some()
                    {
                        n += 1;
                        translated_slug = format!("{slug}-{n}");
                    }
                    content::create_kb_article(
                        pool,
                        tenant_id,
                        &KbArticleInput {
                            category_id,
                            kind: KbArticleKind::Article,
                            slug: translated_slug,
                            locale: to,
                            translation_group_id: Some(row.translation_group_id),
                            title: if title.is_empty() {
                                post.title.clone()
                            } else {
                                title
                            },
                            excerpt: None,
                            body,
                            status: if settings.kb_publish {
                                ContentStatus::Published
                            } else {
                                ContentStatus::Draft
                            },
                            published_at: settings.kb_publish.then(Utc::now),
                            tags: Vec::new(),
                            is_featured: false,
                            sort_order: 0,
                            author_id: None,
                        },
                    )
                    .await?;
                }
                Err(e) => {
                    tracing::warn!(%tenant_id, error = %e, "automatic article translation failed");
                }
            }
        }
        Ok(written)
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

    #[test]
    fn a_translation_is_split_into_title_and_body() {
        assert_eq!(
            split_title("# What is SSL?\n\nIt encrypts.\n\n## More"),
            ("What is SSL?".into(), "It encrypts.\n\n## More".into())
        );
        assert_eq!(
            split_title("Body only."),
            (String::new(), "Body only.".into())
        );
        assert_eq!(other_locale(Locale::Tr), Locale::En);
        assert_eq!(other_locale(Locale::En), Locale::Tr);
    }

    #[test]
    fn stored_settings_without_the_new_fields_still_load() {
        let s: AutoBlogSettings =
            serde_json::from_value(json!({"enabled": true, "times": ["09:30"]})).unwrap();
        assert!(s.enabled && s.translate && !s.kb_enabled && !s.kb_publish);
        assert_eq!(s.kb_times.len(), 3);
    }
}
