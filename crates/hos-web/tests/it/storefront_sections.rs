//! Storefront sections that exist only with content behind them, the dates
//! route pages state, the `/whois` copy, content blocks in knowledge base
//! articles and the metadata overrides of fixed routes (an audit of a real
//! installation found these losing SEO / GEO quality):
//!
//! * `/blog` and `/announcements` without a published item in a language,
//!   and `/domains` / `/whois` without a priced TLD, are `noindex`, left
//!   out of the sitemap (and llms.txt) and not linked from the header,
//!   footer, utility bars or the home hero; they come back with content;
//! * route pages carry a `WebPage` node with `dateModified` where a
//!   truthful date exists;
//! * FAQ blocks of copy pages and KB articles get `FAQPage` markup.
//!
//! Like the other web tests they need the database from `.env`; without it
//! they print a notice and pass. Every test works on its own throw-away
//! tenant.

use crate::biz_support::{post, staff};
use crate::common::{Res, TestApp};
use hos_core::domain::Locale;
use hos_core::money::Currency;
use hos_db::enums::{ContentStatus, KbArticleKind, TldAction};
use hos_db::repo::{catalog, content, domains};
use http::StatusCode;
use rust_decimal::Decimal;
use serde_json::{Value, json};

const TEMPLATES: [&str; 7] = [
    "classic",
    "cloud",
    "corporate",
    "terminal",
    "studio",
    "editorial",
    "atlas",
];

async fn use_template(app: &TestApp, key: &str) {
    app.setting("appearance.template", json!(key)).await;
    hos_web::theme::invalidate(app.tenant_id);
}

async fn default_currency(app: &TestApp) -> Currency {
    catalog::list_currencies(app.pool(), app.tenant_id, true)
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.is_default)
        .map_or(Currency::TRY, |c| c.code)
}

/// `.com.tr` with a registration price: the company sells domains.
async fn priced_tld(app: &TestApp) {
    let tld = domains::upsert_tld(app.pool(), app.tenant_id, &domains::TldInput::new("com.tr"))
        .await
        .expect("tld");
    domains::set_tld_prices(
        app.pool(),
        app.tenant_id,
        tld.id,
        &[domains::TldPriceInput {
            currency: default_currency(app).await,
            action: TldAction::Register,
            years: 1,
            price: Decimal::from(250),
        }],
    )
    .await
    .expect("tld price");
}

async fn blog_post(app: &TestApp, locale: Locale, slug: &str) {
    content::create_blog_post(
        app.pool(),
        app.tenant_id,
        &content::BlogPostInput {
            slug: slug.into(),
            locale,
            translation_group_id: None,
            title: format!("Yazı {slug}"),
            excerpt: None,
            body: "Kısa ve akılda kalıcı bir alan adı seçin.".into(),
            cover_image_url: None,
            category: None,
            tags: Vec::new(),
            status: ContentStatus::Published,
            published_at: Some(chrono::Utc::now()),
            reading_minutes: None,
            author_id: None,
            author_name: None,
        },
    )
    .await
    .expect("blog post");
}

/// The `<head>` of a page.
fn head(res: &Res) -> &str {
    &res.body[..res.body.find("</head>").unwrap_or(res.body.len())]
}

/// Askama's HTML escaping, enough to find a question in the markup.
fn escaped(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&#34;")
        .replace('\'', "&#39;")
}

fn noindex(res: &Res) -> bool {
    head(res).contains("noindex")
}

/// Every JSON-LD node, `@graph` flattened.
fn nodes(res: &Res) -> Vec<Value> {
    let mut out = Vec::new();
    for doc in res.json_ld() {
        match doc.get("@graph").and_then(Value::as_array) {
            Some(graph) => out.extend(graph.iter().cloned()),
            None => out.push(doc),
        }
    }
    out
}

fn of_type<'a>(nodes: &'a [Value], kind: &str) -> Vec<&'a Value> {
    nodes.iter().filter(|n| n["@type"] == kind).collect()
}

/// `href="…"` of links to `path` (exact, default language).
fn links_to(body: &str, path: &str) -> usize {
    body.matches(&format!("href=\"{path}\"")).count()
}

/// The `<loc>` entries of the sitemap.
async fn sitemap_locs(app: &mut TestApp) -> Vec<String> {
    let xml = app.get("/sitemap.xml").await.body;
    xml.split("<loc>")
        .skip(1)
        .map(|s| s[..s.find("</loc>").unwrap()].to_owned())
        .filter(|l| !l.contains("/og/"))
        .collect()
}

fn has_loc(locs: &[String], path: &str) -> bool {
    locs.iter().any(|l| {
        l.split_once("://")
            .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
            .is_some_and(|p| p == path)
    })
}

#[tokio::test]
async fn empty_sections_are_unlinked_noindexed_and_return_with_content() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    // A new company: no posts, no announcements, no TLDs.
    for key in TEMPLATES {
        use_template(&app, key).await;
        let home = app.get("/").await;
        assert_eq!(home.status, StatusCode::OK, "{key}");
        for path in ["/blog", "/announcements", "/domains", "/whois"] {
            assert_eq!(links_to(&home.body, path), 0, "{key}: {path} linked");
        }
        assert!(
            !home.body.contains("class=\"domain-search"),
            "{key}: no domain search without a priced TLD"
        );
        // Still linked: the help centre and the contact page.
        assert!(links_to(&home.body, "/kb") > 0, "{key}");
        assert!(links_to(&home.body, "/contact") > 0, "{key}");
        let en = app.get("/en/").await;
        assert_eq!(links_to(&en.body, "/en/blog"), 0, "{key}");
    }
    use_template(&app, "classic").await;
    for path in [
        "/blog",
        "/en/blog",
        "/announcements",
        "/en/announcements",
        "/domains",
        "/whois",
    ] {
        let res = app.get(path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}");
        assert!(noindex(&res), "{path}: noindex while empty");
    }
    // The empty state sits under the page's H1: an H2, not an H3.
    let blog = app.get("/blog").await;
    let empty = &blog.body[blog.body.find("class=\"empty\"").expect("empty state")..];
    let empty = &empty[..empty.find("</p>").unwrap_or(empty.len())];
    assert!(empty.contains("<h2>") && !empty.contains("<h3>"), "{empty}");
    let locs = sitemap_locs(&mut app).await;
    for path in [
        "/blog",
        "/en/blog",
        "/announcements",
        "/domains",
        "/whois",
        "/en/whois",
    ] {
        assert!(!has_loc(&locs, path), "{path} in the sitemap");
    }
    assert!(has_loc(&locs, "/kb") && has_loc(&locs, "/contact"));
    let llms = app.get("/llms.txt").await;
    assert!(!llms.body.contains("/domains"), "{}", llms.body);

    // Content arrives: a Turkish post, an announcement, a priced TLD.
    blog_post(&app, Locale::Tr, "ilk-yazi").await;
    let notice = content::create_announcement(
        app.pool(),
        app.tenant_id,
        "bakim-duyurusu",
        Locale::Tr,
        None,
        "Planlı bakım",
        None,
        "Pazar gecesi planlı bakım yapılacaktır.",
        ContentStatus::Published,
        Some(chrono::Utc::now()),
    )
    .await
    .expect("announcement");
    priced_tld(&app).await;
    app.state.store_chrome.invalidate_all();
    for key in TEMPLATES {
        use_template(&app, key).await;
        let home = app.get("/").await;
        assert!(links_to(&home.body, "/blog") > 0, "{key}: blog linked");
        assert!(
            links_to(&home.body, "/domains") > 0,
            "{key}: domains linked"
        );
        assert!(links_to(&home.body, "/announcements") > 0, "{key}");
        assert!(
            home.body.contains("class=\"domain-search"),
            "{key}: the hero searches domains again"
        );
        // English has no post: no English blog link.
        let en = app.get("/en/").await;
        assert_eq!(links_to(&en.body, "/en/blog"), 0, "{key}");
        assert!(links_to(&en.body, "/en/domains") > 0, "{key}");
    }
    use_template(&app, "classic").await;
    for path in ["/blog", "/announcements", "/domains", "/whois"] {
        let res = app.get(path).await;
        assert!(!noindex(&res), "{path}: indexable with content");
    }
    let en_blog = app.get("/en/blog").await;
    assert!(noindex(&en_blog), "still empty in English");
    // The Turkish blog does not announce the empty English one.
    let tr_blog = app.get("/blog").await;
    assert!(
        !head(&tr_blog).contains("hreflang=\"en\""),
        "{}",
        head(&tr_blog)
    );
    let locs = sitemap_locs(&mut app).await;
    for path in ["/blog", "/announcements", "/domains", "/whois", "/en/whois"] {
        assert!(has_loc(&locs, path), "{path} listed");
    }
    assert!(!has_loc(&locs, "/en/blog"), "no English posts");
    assert!(app.get("/llms.txt").await.body.contains("/domains"));

    // An announcement marked noindex says so on its own page and leaves the
    // sitemap.
    let shown = app.get("/announcements/bakim-duyurusu").await;
    assert_eq!(shown.status, StatusCode::OK);
    assert!(!noindex(&shown), "indexable by default");
    hos_db::repo::seo::upsert_seo_meta(
        app.pool(),
        app.tenant_id,
        &hos_db::repo::seo::SeoTarget::Entity(
            hos_db::enums::SeoEntityType::Announcement,
            notice.id.into_uuid(),
        ),
        Locale::Tr,
        &hos_db::repo::seo::SeoMetaInput {
            noindex: true,
            ..Default::default()
        },
    )
    .await
    .expect("seo meta");
    assert!(noindex(&app.get("/announcements/bakim-duyurusu").await));
    let locs = sitemap_locs(&mut app).await;
    assert!(!has_loc(&locs, "/announcements/bakim-duyurusu"));
    app.cleanup().await;
}

#[tokio::test]
async fn route_pages_state_when_their_content_changed() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    // Without a help article the help centre has no date of its own.
    let kb = app.get("/kb").await;
    assert!(
        of_type(&nodes(&kb), "CollectionPage").is_empty(),
        "no date, no node"
    );
    blog_post(&app, Locale::Tr, "tarihli-yazi").await;
    blog_post(&app, Locale::En, "dated-post").await;
    content::create_kb_article(
        app.pool(),
        app.tenant_id,
        &content::KbArticleInput {
            category_id: None,
            kind: KbArticleKind::Article,
            slug: "tarihli-makale".into(),
            locale: Locale::Tr,
            translation_group_id: None,
            title: "Tarihli makale".into(),
            excerpt: None,
            body: "Bir yardım makalesi.".into(),
            status: ContentStatus::Published,
            published_at: Some(chrono::Utc::now()),
            tags: Vec::new(),
            is_featured: false,
            sort_order: 0,
            author_id: None,
        },
    )
    .await
    .expect("kb article");
    priced_tld(&app).await;
    app.state.store_chrome.invalidate_all();
    let modified = |res: &Res, kind: &str| -> Option<String> {
        of_type(&nodes(res), kind)
            .first()
            .and_then(|n| n["dateModified"].as_str())
            .map(str::to_owned)
    };
    // Listings: the newest item; copy routes: their copy page.
    for (path, kind) in [
        ("/blog", "CollectionPage"),
        ("/en/blog", "CollectionPage"),
        ("/kb", "CollectionPage"),
        ("/contact", "ContactPage"),
        ("/whois", "WebPage"),
        ("/domains", "WebPage"),
        ("/status", "WebPage"),
        ("/", "WebPage"),
    ] {
        let res = app.get(path).await;
        assert_eq!(res.status, StatusCode::OK, "{path}");
        let date = modified(&res, kind);
        assert!(
            date.as_deref().is_some_and(|d| d.starts_with("20")),
            "{path}: {kind}.dateModified in {:?}",
            nodes(&res)
        );
    }
    // No truthful date, no node: an empty announcements page.
    let res = app.get("/announcements").await;
    assert!(of_type(&nodes(&res), "CollectionPage").is_empty());
    app.cleanup().await;
}

#[tokio::test]
async fn whois_copy_and_faq_blocks_bring_faq_markup() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    priced_tld(&app).await;
    app.state.store_chrome.invalidate_all();
    // The seeded copy: title, the definition as lead and meta description,
    // FAQ accordion with matching FAQPage markup.
    let whois = app.get("/whois").await;
    assert_eq!(whois.status, StatusCode::OK);
    assert!(
        whois.body.contains("<h1>Whois sorgulama</h1>"),
        "copy title"
    );
    assert!(
        head(&whois).contains("WHOIS sorgulama, bir alan adının kayıtlı olup olmadığını"),
        "lead as meta description: {}",
        head(&whois)
    );
    let whois_nodes = nodes(&whois);
    let faq = of_type(&whois_nodes, "FAQPage");
    assert_eq!(faq.len(), 1, "FAQPage");
    for q in faq[0]["mainEntity"].as_array().unwrap() {
        let name = q["name"].as_str().unwrap();
        assert!(
            whois.body.contains(name) || whois.body.contains(&escaped(name)),
            "question visible: {name}"
        );
    }
    let en = app.get("/en/whois").await;
    assert!(en.body.contains("<h1>Whois lookup</h1>"));
    assert_eq!(of_type(&nodes(&en), "FAQPage").len(), 1);
    // The copy slug never renders on its own.
    assert_eq!(
        app.get("/whois.md").await.status,
        StatusCode::OK,
        "Markdown twin"
    );

    // /status: an FAQ block in its copy is marked up; without one, none.
    let status = app.get("/status").await;
    assert!(of_type(&nodes(&status), "FAQPage").is_empty());
    sqlx::query(
        "update pages set body = body || $2 where tenant_id = $1 and locale = 'tr' and slug = 'durum'",
    )
    .bind(app.tenant_id)
    .bind("\n\n:::faq Kesintiler hakkında\n### Bakım ne zaman duyurulur?\nPlanlı bakımlar önceden bu sayfada duyurulur.\n:::\n")
    .execute(app.pool())
    .await
    .unwrap();
    let status = app.get("/status").await;
    let status_nodes = nodes(&status);
    let faq = of_type(&status_nodes, "FAQPage");
    assert_eq!(faq.len(), 1, "status FAQPage");
    assert!(status.body.contains("Bakım ne zaman duyurulur?"));
    app.cleanup().await;
}

#[tokio::test]
async fn kb_articles_render_blocks_and_categories_their_intro() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let category = content::create_kb_category_full(
        app.pool(),
        app.tenant_id,
        &content::KbCategoryInput {
            slug: "alan-adlari".into(),
            name: "Alan adları".into(),
            description: Some("Alan adı kaydı ve DNS ayarları.".into()),
            intro: Some("## Bu kategoride\n\nAlan adı **kaydı**, transferi ve DNS kayıtları.".into()),
            translations: json!({"en": {"name": "Domains", "description": "Domain registration and DNS.", "intro": "Domain **registration** and DNS records."}}),
            icon: None,
            is_hidden: false,
            sort_order: 0,
        },
    )
    .await
    .expect("category");
    let article = |slug: &str, body: &str| content::KbArticleInput {
        category_id: Some(category.id),
        kind: KbArticleKind::Article,
        slug: slug.into(),
        locale: Locale::Tr,
        translation_group_id: None,
        title: format!("Makale {slug}"),
        excerpt: None,
        body: body.into(),
        status: ContentStatus::Published,
        published_at: Some(chrono::Utc::now()),
        tags: Vec::new(),
        is_featured: false,
        sort_order: 0,
        author_id: None,
    };
    content::create_kb_article(
        app.pool(),
        app.tenant_id,
        &article(
            "dns-kayitlari",
            "DNS kayıtları, alan adının hangi sunucuya yönleneceğini belirleyen ayarlardır.\n\n## A kaydı\n\nIPv4 adresi.\n\n:::faq Sık sorulanlar\n### DNS değişikliği ne kadar sürer?\nGenellikle birkaç saat içinde yayılır.\n\n### TTL nedir?\nKaydın önbellekte tutulma süresidir.\n:::\n\n:::todo Personel notu\nYalnızca editörler görür.\n:::\n",
        ),
    )
    .await
    .expect("article with blocks");
    content::create_kb_article(
        app.pool(),
        app.tenant_id,
        &article(
            "duz-makale",
            "Düz bir makale.\n\n```text\n:::faq Kod örneği\n```\n",
        ),
    )
    .await
    .expect("plain article");

    let res = app.get("/kb/dns-kayitlari").await;
    assert_eq!(res.status, StatusCode::OK, "{}", res.body);
    assert!(
        res.body.contains("class=\"article-blocks\""),
        "blocks rendered"
    );
    assert!(res.body.contains("DNS değişikliği ne kadar sürer?"));
    assert!(!res.body.contains(":::"), "no raw directives");
    assert!(
        !res.body.contains("Yalnızca editörler görür"),
        "todo hidden"
    );
    let n = nodes(&res);
    let faq = of_type(&n, "FAQPage");
    assert_eq!(faq.len(), 1, "FAQPage for the visible FAQ block");
    assert_eq!(faq[0]["mainEntity"].as_array().unwrap().len(), 2);
    assert_eq!(of_type(&n, "TechArticle").len(), 1);
    // The metadata line is a <div>, its items separated.
    assert!(res.body.contains("<div class=\"article-meta\">"));
    let md = app.get("/kb/dns-kayitlari.md").await;
    assert!(
        md.body.contains("### TTL nedir?") && !md.body.contains(":::"),
        "{}",
        md.body
    );
    // A plain article (a directive only inside a code sample) is unchanged.
    let plain = app.get("/kb/duz-makale").await;
    assert!(plain.body.contains("<div class=\"prose\">"));
    assert!(plain.body.contains(":::faq Kod örneği"), "code sample kept");
    assert!(of_type(&nodes(&plain), "FAQPage").is_empty());

    // The category: short description as lead and meta description, the
    // longer intro on the page.
    let cat = app.get("/kb/category/alan-adlari").await;
    assert!(
        cat.body.contains("<strong>kaydı</strong>"),
        "intro rendered"
    );
    assert!(head(&cat).contains("content=\"Alan adı kaydı ve DNS ayarları.\""));
    assert!(!head(&cat).contains("Bu kategoride"));
    let cat_en = app.get("/en/kb/category/alan-adlari").await;
    assert!(cat_en.body.contains("<strong>registration</strong>"));
    app.cleanup().await;
}

#[tokio::test]
async fn admin_edits_fixed_route_meta_and_kb_category_intro() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let csrf = staff(&mut app, "owner").await;
    let list = app.get("/admin/seo/meta").await;
    assert_eq!(list.status, StatusCode::OK);
    for key in [
        "kb",
        "blog",
        "announcements",
        "domains",
        "whois",
        "status",
        "contact",
    ] {
        assert!(
            list.body.contains(&format!("/admin/seo/meta/route/{key}")),
            "{key} listed"
        );
    }
    let edit = app.get("/admin/seo/meta/route/kb").await;
    assert_eq!(edit.status, StatusCode::OK, "{}", edit.body);
    assert_eq!(
        app.get("/admin/seo/meta/route/cart").await.status,
        StatusCode::NOT_FOUND
    );
    let r = post(
        &mut app,
        "/admin/seo/meta/route/kb",
        &csrf,
        &[
            ("tr_meta_title", "Destek rehberleri"),
            ("tr_meta_description", "Kurulum ve yönetim rehberleri."),
            ("en_meta_title", "Support guides"),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let kb = app.get("/kb").await;
    assert!(
        head(&kb).contains("<title>Destek rehberleri</title>"),
        "{}",
        head(&kb)
    );
    assert!(head(&kb).contains("Kurulum ve yönetim rehberleri."));
    let kb_en = app.get("/en/kb").await;
    assert!(head(&kb_en).contains("<title>Support guides</title>"));

    // KB category: the intro fields save both languages; its metadata is
    // editable like a product group's.
    let r = post(
        &mut app,
        "/admin/support/kb/categories",
        &csrf,
        &[
            ("name", "Faturalandırma"),
            ("name_en", "Billing"),
            ("slug", "faturalandirma"),
            ("description", "Fatura ve ödeme soruları."),
            (
                "intro",
                "Faturalarınızı **panelden** indirebilirsiniz.\r\n\r\nİkinci paragraf.",
            ),
            ("intro_en", "Download your invoices **in the panel**."),
        ],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
    let row = content::kb_category_by_slug(app.pool(), app.tenant_id, "faturalandirma")
        .await
        .unwrap()
        .expect("category saved");
    assert_eq!(
        row.intro.as_deref(),
        Some("Faturalarınızı **panelden** indirebilirsiniz.\n\nİkinci paragraf.")
    );
    assert_eq!(
        row.translations["en"]["intro"],
        "Download your invoices **in the panel**."
    );
    let meta = app
        .get(&format!("/admin/seo/meta/kb_category/{}", row.id))
        .await;
    assert_eq!(meta.status, StatusCode::OK, "{}", meta.body);
    assert!(
        app.get("/admin/seo/meta")
            .await
            .body
            .contains("/kb/category/faturalandirma")
    );
    app.cleanup().await;
}

/// A product group must not take a slug a route owns — the copy slugs of
/// route pages (`contact`, `domains`, `home`, `whois` …) or an area /
/// listing (`kb`, `blog`, `cart` …): its page would never be reachable.
#[tokio::test]
async fn product_groups_cannot_take_route_slugs() {
    let Some(mut app) = TestApp::new().await else {
        return;
    };
    let csrf = staff(&mut app, "owner").await;
    for slug in [
        "contact",
        "domains",
        "home",
        "whois",
        "status",
        "kb",
        "blog",
        "downloads",
    ] {
        let r = post(
            &mut app,
            "/admin/catalog/groups",
            &csrf,
            &[("name", "Grup"), ("slug", slug)],
        )
        .await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{slug}");
        let back = app.get("/admin/catalog/groups").await;
        assert!(
            back.body.contains(&format!("“{slug}”")),
            "{slug}: the reason is shown"
        );
    }
    let groups = catalog::list_product_groups(app.pool(), app.tenant_id, true)
        .await
        .unwrap();
    assert!(groups.is_empty(), "nothing created: {groups:?}");
    // A name that slugifies to a route is caught as well.
    post(
        &mut app,
        "/admin/catalog/groups",
        &csrf,
        &[("name", "Domains")],
    )
    .await;
    // Renaming an existing group onto a route slug is refused.
    let r = post(
        &mut app,
        "/admin/catalog/groups",
        &csrf,
        &[("name", "Sunucular"), ("slug", "sunucular")],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let groups = catalog::list_product_groups(app.pool(), app.tenant_id, true)
        .await
        .unwrap();
    assert_eq!(groups.len(), 1, "{groups:?}");
    let r = post(
        &mut app,
        &format!("/admin/catalog/groups/{}", groups[0].id),
        &csrf,
        &[("name", "Sunucular"), ("slug", "whois")],
    )
    .await;
    assert_eq!(r.status, StatusCode::SEE_OTHER);
    let groups = catalog::list_product_groups(app.pool(), app.tenant_id, true)
        .await
        .unwrap();
    assert_eq!(groups[0].slug, "sunucular", "rename refused");
    app.cleanup().await;
}
