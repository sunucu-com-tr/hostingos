//! `/admin/mailings` — one e-mail to many clients: a draft, a preview with
//! the number of recipients, a test to the author, one confirmed send, the
//! delivery report. Needs `settings.manage`: a mistake here reaches everyone.
//!
//! A notice goes to every chosen client; a campaign only to those who opted
//! in, with an unsubscribe link. Messages leave at [`PER_MINUTE`].

use askama::Template;
use axum::Router;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{get, post};
use chrono::{TimeDelta, Utc};
use hos_core::ids::{ClientGroupId, ProductId};
use hos_db::repo::clients::{self, ClientGroupRow};
use hos_db::repo::mail::{self as mail_repo, NewEmailLog};
use hos_db::repo::mailings::{
    self as repo, MailingAudience, MailingId, MailingInput, MailingKind, MailingReport, MailingRow,
};
use hos_mail::layout::{Brand, LayoutOptions};
use hos_mail::template::RenderedEmail;
use serde_json::json;
use uuid::Uuid;

use super::catalog::product_choices;
use super::common::{self, Audit, FormData, done, failed};
use crate::error::{AppError, AppResult};
use crate::extract::{CurrentStaff, RequirePermission, perm};
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::view::{PageCtx, render};

/// Sending pace: gentle on the mail provider's limits and on its opinion of
/// the sender.
const PER_MINUTE: i64 = 30;

const BACK: &str = "/admin/mailings";

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/mailings", get(list).post(create))
        .route("/admin/mailings/{id}", get(show).post(update))
        .route("/admin/mailings/{id}/test", post(test))
        .route("/admin/mailings/{id}/send", post(send))
        .route("/admin/mailings/{id}/delete", post(delete))
}

fn path(id: MailingId) -> String {
    format!("{BACK}/{id}")
}

#[derive(Template)]
#[template(path = "admin/mailings.html")]
struct MailingsPage {
    ctx: PageCtx,
    rows: Vec<MailingRow>,
    products: Vec<(ProductId, String)>,
    groups: Vec<ClientGroupRow>,
    current: Option<Current>,
}
crate::page!(MailingsPage);

struct Current {
    row: MailingRow,
    /// Draft: who would get it now. Sent: who it was queued for.
    recipients: usize,
    minutes: i64,
    preview_html: String,
    report: MailingReport,
    failures: Vec<(String, String)>,
}

impl MailingsPage {
    /// The draft in the form (none for a new or an already sent mailing).
    fn draft(&self) -> Option<&MailingRow> {
        self.current
            .as_ref()
            .map(|c| &c.row)
            .filter(|r| r.is_draft())
    }
    fn form_action(&self) -> String {
        match self.draft() {
            Some(d) => self.url(path(d.id)),
            None => self.url(BACK),
        }
    }
    fn form_title(&self) -> String {
        self.t(if self.draft().is_some() {
            "mailings.edit"
        } else {
            "mailings.new"
        })
    }
    fn value(&self, field: &str) -> String {
        match (self.draft(), field) {
            (Some(d), "subject") => d.subject.clone(),
            (Some(d), "body") => d.body.clone(),
            (Some(d), "kind") => d.kind.as_str().into(),
            (Some(d), "audience") => d.audience.as_str().into(),
            (Some(d), "group_id") => d.group_id.map(|g| g.to_string()).unwrap_or_default(),
            (None, "kind") => MailingKind::Notice.as_str().into(),
            (None, "audience") => MailingAudience::All.as_str().into(),
            _ => String::new(),
        }
    }
    fn kinds(&self) -> Vec<(String, String)> {
        common::enum_options(self, MailingKind::ALL, |k| k.as_str(), "mailings.kind")
    }
    fn audiences(&self) -> Vec<(String, String)> {
        common::enum_options(
            self,
            MailingAudience::ALL,
            |a| a.as_str(),
            "mailings.audience",
        )
    }
    fn group_options(&self) -> Vec<(String, String)> {
        std::iter::once((String::new(), "—".to_owned()))
            .chain(
                self.groups
                    .iter()
                    .map(|g| (g.id.to_string(), g.name.clone())),
            )
            .collect()
    }
    fn product_checked(&self, p: &ProductId) -> bool {
        self.draft()
            .is_some_and(|d| d.product_ids.contains(&p.into_uuid()))
    }
    fn kind_label(&self, m: &MailingRow) -> String {
        self.t(&format!("mailings.kind.{}", m.kind.as_str()))
    }
    fn audience_label(&self, m: &MailingRow) -> String {
        match m.audience {
            MailingAudience::All => self.t("mailings.audience.all"),
            MailingAudience::Group => m
                .group_id
                .and_then(|id| self.groups.iter().find(|g| g.id == id))
                .map_or_else(|| "—".to_owned(), |g| g.name.clone()),
            MailingAudience::Products => {
                let names: Vec<&str> = self
                    .products
                    .iter()
                    .filter(|(id, _)| m.product_ids.contains(&id.into_uuid()))
                    .map(|(_, n)| n.as_str())
                    .collect();
                if names.is_empty() {
                    "—".to_owned()
                } else {
                    names.join(", ")
                }
            }
        }
    }
}

async fn render_page(
    state: &AppState,
    tenant: &Tenant,
    staff: &CurrentStaff,
    mut ctx: PageCtx,
    row: Option<MailingRow>,
) -> AppResult<Response> {
    let title = ctx.t("mailings.title");
    common::page(&mut ctx, staff, &title, &[]);
    let current = match row {
        Some(row) => {
            let recipients = if row.is_draft() {
                repo::recipients(&state.pool, tenant.id, &row).await?.len()
            } else {
                usize::try_from(row.recipient_count).unwrap_or(0)
            };
            let count = i64::try_from(recipients).unwrap_or(0);
            Some(Current {
                recipients,
                minutes: ((count + PER_MINUTE - 1) / PER_MINUTE).max(1),
                preview_html: crate::markdown::render(&row.body),
                report: repo::report(&state.pool, tenant.id, row.id).await?,
                failures: repo::failures(&state.pool, tenant.id, row.id).await?,
                row,
            })
        }
        None => None,
    };
    render(&MailingsPage {
        rows: repo::list(&state.pool, tenant.id, 100).await?,
        products: product_choices(state, tenant).await?,
        groups: clients::list_groups(&state.pool, tenant.id).await?,
        current,
        ctx,
    })
}

async fn load(state: &AppState, tenant: &Tenant, id: Uuid) -> AppResult<MailingRow> {
    repo::get(&state.pool, tenant.id, id.into())
        .await?
        .ok_or(AppError::NotFound)
}

async fn list(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    ctx: PageCtx,
) -> AppResult<Response> {
    render_page(&state, &tenant, &staff, ctx, None).await
}

async fn show(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
) -> AppResult<Response> {
    let row = load(&state, &tenant, id).await?;
    render_page(&state, &tenant, &staff, ctx, Some(row)).await
}

/// The checked form; the products and the group must be this site's.
async fn input(
    state: &AppState,
    tenant: &Tenant,
    f: &FormData,
) -> AppResult<Result<MailingInput, &'static str>> {
    let subject = f.text("subject", 200).replace(['\r', '\n'], " ");
    let body = f.body("body", 20_000);
    if subject.is_empty() || body.is_empty() {
        return Ok(Err("mailings.text_required"));
    }
    let (Some(kind), Some(audience)) = (
        f.parse::<MailingKind>("kind"),
        f.parse::<MailingAudience>("audience"),
    ) else {
        return Ok(Err("mailings.audience_required"));
    };
    // Products ticked but another audience chosen: ask, never write to
    // everybody by accident.
    if audience != MailingAudience::Products && !f.ids::<ProductId>("product_ids").is_empty() {
        return Ok(Err("mailings.products_unused"));
    }
    let mut product_ids: Vec<ProductId> = Vec::new();
    let mut group_id: Option<ClientGroupId> = None;
    match audience {
        MailingAudience::All => {}
        MailingAudience::Products => {
            product_ids = f.ids("product_ids");
            product_ids.sort_by_key(|p| p.into_uuid());
            product_ids.dedup();
            for p in &product_ids {
                hos_db::repo::catalog::get_product(&state.pool, tenant.id, *p)
                    .await?
                    .ok_or(AppError::NotFound)?;
            }
            if product_ids.is_empty() {
                return Ok(Err("mailings.audience_required"));
            }
        }
        MailingAudience::Group => {
            group_id = f.id("group_id");
            let groups = clients::list_groups(&state.pool, tenant.id).await?;
            if !groups.iter().any(|g| Some(g.id) == group_id) {
                return Ok(Err("mailings.audience_required"));
            }
        }
    }
    Ok(Ok(MailingInput {
        kind,
        subject,
        body,
        audience,
        product_ids,
        group_id,
    }))
}

async fn create(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    ctx: PageCtx,
    f: FormData,
) -> AppResult<Response> {
    let m = match input(&state, &tenant, &f).await? {
        Ok(m) => m,
        Err(key) => return Ok(failed(&ctx, BACK, ctx.t(key))),
    };
    let id = repo::create(&state.pool, tenant.id, staff.user_id, &m).await?;
    Ok(done(&ctx, &path(id), "mailings.saved"))
}

async fn update(
    State(state): State<AppState>,
    tenant: Tenant,
    _: RequirePermission<perm::SettingsManage>,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
    f: FormData,
) -> AppResult<Response> {
    let row = load(&state, &tenant, id).await?;
    let back = path(row.id);
    let m = match input(&state, &tenant, &f).await? {
        Ok(m) => m,
        Err(key) => return Ok(failed(&ctx, &back, ctx.t(key))),
    };
    if !repo::update(&state.pool, tenant.id, row.id, &m).await? {
        return Ok(failed(&ctx, &back, ctx.t("mailings.already_sent")));
    }
    Ok(done(&ctx, &back, "mailings.saved"))
}

/// Sends the draft to the signed-in staff member only.
async fn test(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
) -> AppResult<Response> {
    let row = load(&state, &tenant, id).await?;
    super::mailer::queue_custom_email(
        &state,
        &tenant,
        &staff.user.email,
        None,
        staff.user.locale,
        None,
        &row.subject,
        &row.body,
    )
    .await?;
    Ok(done(&ctx, &path(row.id), "mailings.test_queued"))
}

/// Queues the mailing for everybody. The confirmed number must still be the
/// number of recipients; the draft is claimed in the same transaction, so a
/// double click sends once.
async fn send(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
    f: FormData,
) -> AppResult<Response> {
    let id = load(&state, &tenant, id).await?.id;
    let back = path(id);
    let base = state.billing.tenant_url(tenant.id).await?;
    let now = Utc::now();
    let mut tx = state.pool.begin().await?;
    let Some(row) = repo::claim(&mut *tx, tenant.id, id, now).await? else {
        return Ok(failed(&ctx, &back, ctx.t("mailings.already_sent")));
    };
    let recipients = repo::recipients(&mut *tx, tenant.id, &row).await?;
    if recipients.is_empty() {
        return Ok(failed(&ctx, &back, ctx.t("mailings.no_recipients")));
    }
    if f.int("expected").ok().flatten() != i64::try_from(recipients.len()).ok() {
        return Ok(failed(&ctx, &back, ctx.t("mailings.count_changed")));
    }
    let html = crate::markdown::render(&row.body);
    for (i, r) in (0_i64..).zip(&recipients) {
        let mut brand = Brand::from_tenant(&tenant.0);
        if row.kind == MailingKind::Campaign {
            brand.unsubscribe_url = Some(repo::unsubscribe_url(&base, r.unsubscribe_token));
        }
        let email = hos_mail::layout::apply(
            &brand,
            RenderedEmail {
                subject: row.subject.clone(),
                html: html.clone(),
                text: row.body.clone(),
                headers: Vec::new(),
            },
            &LayoutOptions {
                preheader: None,
                locale: r.locale,
            },
        );
        let log_id = mail_repo::log_email(
            &mut *tx,
            tenant.id,
            &NewEmailLog {
                client_id: Some(r.client_id),
                to_address: r.email.clone(),
                from_address: tenant.branding.email_from_address.clone(),
                subject: email.subject,
                body_html: Some(email.html),
                body_text: Some(email.text),
                related: Some((repo::RELATED.to_owned(), id.into_uuid())),
                ..NewEmailLog::default()
            },
        )
        .await?;
        let at = now + TimeDelta::seconds(i * 60 / PER_MINUTE);
        hos_billing::jobs::enqueue_mailing_email(&mut tx, tenant.id, log_id, at).await?;
    }
    let n = i32::try_from(recipients.len()).unwrap_or(i32::MAX);
    repo::set_recipient_count(&mut *tx, tenant.id, id, n).await?;
    tx.commit().await?;
    au.log(
        &state,
        "mailing.send",
        Some(("mailing", id.into_uuid())),
        json!({"subject": row.subject, "kind": row.kind.as_str(), "recipients": n, "by": staff.user_id}),
    )
    .await?;
    Ok(done(&ctx, &back, "mailings.queued"))
}

async fn delete(
    State(state): State<AppState>,
    tenant: Tenant,
    _: RequirePermission<perm::SettingsManage>,
    Path(id): Path<Uuid>,
    ctx: PageCtx,
) -> AppResult<Response> {
    let row = load(&state, &tenant, id).await?;
    if !repo::delete(&state.pool, tenant.id, row.id).await? {
        return Ok(failed(&ctx, &path(row.id), ctx.t("mailings.already_sent")));
    }
    Ok(done(&ctx, BACK, "mailings.deleted"))
}
