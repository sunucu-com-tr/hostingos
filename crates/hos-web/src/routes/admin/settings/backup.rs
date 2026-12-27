//! Database backup to the owner's Google Drive (`/admin/settings/backup`,
//! single-company installations only; see `hos_billing::backup`).
//!
//! The owner enters the OAuth client of a Google Cloud project of their
//! own, is sent to Google's consent page and comes back to
//! `/admin/settings/backup/callback`. Afterwards the `database_backup`
//! task uploads a dump every night; this page shows the last outcome and
//! the dumps in the Drive folder, and starts a backup by hand.

use std::collections::HashMap;

use askama::Template;
use axum::Router;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use hos_billing::backup::{BackupStatus, DriveClient, MAX_KEEP};
use hos_billing::jobs::{self as bjobs, JobKind, JobRequest, TenantPayload};
use serde_json::json;

use super::{page_chrome, tabs};
use crate::error::{AppError, AppResult};
use crate::extract::{RequirePermission, perm};
use crate::routes::admin::common::{self, Audit, FormData, done, failed};
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::view::{NavItem, PageCtx, render};

const BACK: &str = "/admin/settings/backup";
const CALLBACK: &str = "/admin/settings/backup/callback";

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(BACK, get(page).post(save))
        .route("/admin/settings/backup/connect", post(connect))
        .route(CALLBACK, get(callback))
        .route("/admin/settings/backup/disconnect", post(disconnect))
        .route("/admin/settings/backup/run", post(run_now))
}

/// A dump in the Drive folder, formatted.
struct FileRow {
    name: String,
    size: String,
    created: String,
}

#[derive(Template)]
#[template(path = "admin/settings/backup.html")]
struct BackupPage {
    ctx: PageCtx,
    tabs: Vec<NavItem>,
    active: String,
    status: BackupStatus,
    /// Address to enter as "authorised redirect URI" in Google Cloud.
    redirect_uri: String,
    /// Last run, formatted (empty = never).
    last_run: String,
    last_size: String,
    files: Vec<FileRow>,
    /// Why the folder could not be read (empty = it could).
    files_error: String,
    max_keep: i64,
}
crate::page!(BackupPage);

impl BackupPage {
    fn last_ok(&self) -> bool {
        self.status.state.as_ref().is_some_and(|s| s.ok)
    }

    fn last_message(&self) -> &str {
        self.status
            .state
            .as_ref()
            .map_or("", |s| s.message.as_str())
    }
}

/// The feature exists only where the database holds one company.
fn single(ctx: &PageCtx) -> AppResult<()> {
    if ctx.single_company() {
        Ok(())
    } else {
        Err(AppError::NotFound)
    }
}

/// A backup holds every client record and password hash: only an owner may
/// choose where it goes or send one, not everybody who manages settings.
async fn owner_only(
    state: &AppState,
    tenant: &Tenant,
    staff: &crate::extract::CurrentStaff,
) -> AppResult<()> {
    let owner = hos_db::repo::identity::user_roles(&state.pool, tenant.id, staff.user.id)
        .await?
        .iter()
        .any(crate::routes::admin::staff::is_owner_role);
    if owner {
        Ok(())
    } else {
        Err(hos_core::CoreError::Forbidden("only an owner may manage backups".into()).into())
    }
}

/// Where Google sends the owner back to (never localized: it has to match
/// the address entered in Google Cloud character for character).
fn redirect_uri(ctx: &PageCtx) -> String {
    format!("{}{CALLBACK}", ctx.origin.trim_end_matches('/'))
}

fn human_size(bytes: i64) -> String {
    #[allow(clippy::cast_precision_loss)]
    let b = bytes.max(0) as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GB", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.1} MB", b / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB", (b / 1024.0).ceil())
    }
}

fn when(ctx: &PageCtx, rfc3339: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(rfc3339)
        .map(|t| ctx.datetime(&t.with_timezone(&chrono::Utc)))
        .unwrap_or_default()
}

async fn page(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    single(&ctx)?;
    let status = state.billing.backup_status(tenant.id).await?;
    let (mut files, mut files_error) = (Vec::new(), String::new());
    if status.connected() {
        let listed = match DriveClient::new() {
            Ok(client) => state.billing.backup_files(tenant.id, &client).await,
            Err(e) => Err(e.into()),
        };
        match listed {
            Ok(list) => {
                files = list
                    .iter()
                    .map(|f| FileRow {
                        name: f.name.clone(),
                        size: human_size(f.size),
                        created: when(&ctx, &f.created),
                    })
                    .collect();
            }
            Err(e) => files_error = e.to_string(),
        }
    }
    let (last_run, last_size) = status.state.as_ref().map_or_else(Default::default, |s| {
        (when(&ctx, &s.at), human_size(s.size))
    });
    page_chrome(&mut ctx, &staff, "admin_settings.tabs.backup");
    render(&BackupPage {
        tabs: tabs(&ctx),
        active: ctx.url(BACK),
        redirect_uri: redirect_uri(&ctx),
        status,
        last_run,
        last_size,
        files,
        files_error,
        max_keep: MAX_KEEP,
        ctx,
    })
}

async fn save(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
    form: FormData,
) -> AppResult<Response> {
    single(&ctx)?;
    owner_only(&state, &tenant, &staff).await?;
    let enabled = form.flag("enabled");
    let Ok(Some(keep)) = form.int("keep") else {
        return Ok(failed(
            &ctx,
            BACK,
            ctx.tv("admin_settings.backup.keep_invalid", "max", MAX_KEEP),
        ));
    };
    if !(1..=MAX_KEEP).contains(&keep) {
        return Ok(failed(
            &ctx,
            BACK,
            ctx.tv("admin_settings.backup.keep_invalid", "max", MAX_KEEP),
        ));
    }
    state
        .billing
        .backup_set_schedule(tenant.id, enabled, keep)
        .await?;
    au.log(
        &state,
        "settings.backup_schedule",
        None,
        json!({"enabled": enabled, "keep": keep}),
    )
    .await?;
    Ok(done(&ctx, BACK, "admin_settings.backup.saved"))
}

/// Stores the OAuth client and sends the owner to Google's consent page.
async fn connect(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
    form: FormData,
) -> AppResult<Response> {
    single(&ctx)?;
    owner_only(&state, &tenant, &staff).await?;
    let client_id = form.text("client_id", 200);
    let client_secret = form.text("client_secret", 200);
    let status = state.billing.backup_status(tenant.id).await?;
    if client_id.is_empty() {
        return Ok(failed(
            &ctx,
            BACK,
            ctx.t("admin_settings.backup.client_id_required"),
        ));
    }
    if client_secret.is_empty() && !status.has_secret {
        return Ok(failed(
            &ctx,
            BACK,
            ctx.t("admin_settings.backup.client_secret_required"),
        ));
    }
    let started = state
        .billing
        .backup_begin_connect(tenant.id, &client_id, &client_secret, &redirect_uri(&ctx))
        .await;
    match started {
        Ok(url) => {
            au.log(&state, "settings.backup_connect_start", None, json!({}))
                .await?;
            Ok(Redirect::to(&url).into_response())
        }
        Err(e) => common::outcome(&ctx, BACK, Err::<(), _>(e), "admin_settings.backup.saved"),
    }
}

/// Google sends the owner back here with `code` and `state` (or `error`
/// when the consent was refused).
async fn callback(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
    Query(q): Query<HashMap<String, String>>,
) -> AppResult<Response> {
    single(&ctx)?;
    owner_only(&state, &tenant, &staff).await?;
    let get = |k: &str| q.get(k).map(String::as_str).unwrap_or_default();
    if !get("error").is_empty() || get("code").is_empty() {
        return Ok(failed(
            &ctx,
            BACK,
            ctx.t("admin_settings.backup.consent_refused"),
        ));
    }
    let client = DriveClient::new().map_err(hos_core::CoreError::from)?;
    let result = state
        .billing
        .backup_finish_connect(
            tenant.id,
            &client,
            get("state"),
            get("code"),
            &redirect_uri(&ctx),
        )
        .await;
    if let Ok(status) = &result {
        au.log(
            &state,
            "settings.backup_connect",
            None,
            json!({"account": status.account}),
        )
        .await?;
    }
    common::outcome(&ctx, BACK, result, "admin_settings.backup.connected_flash")
}

async fn disconnect(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
) -> AppResult<Response> {
    single(&ctx)?;
    owner_only(&state, &tenant, &staff).await?;
    state.billing.backup_disconnect(tenant.id).await?;
    au.log(&state, "settings.backup_disconnect", None, json!({}))
        .await?;
    Ok(done(&ctx, BACK, "admin_settings.backup.disconnected"))
}

/// Queues one backup now (at most one a minute).
async fn run_now(
    State(state): State<AppState>,
    tenant: Tenant,
    RequirePermission { staff, .. }: RequirePermission<perm::SettingsManage>,
    au: Audit,
    ctx: PageCtx,
) -> AppResult<Response> {
    single(&ctx)?;
    owner_only(&state, &tenant, &staff).await?;
    if let Err(e) = state.billing.backup_request(tenant.id).await {
        return common::outcome(&ctx, BACK, Err::<(), _>(e), "admin_settings.backup.queued");
    }
    let mut conn = state.pool.acquire().await?;
    let req = JobRequest::new(
        JobKind::DatabaseBackup,
        Some(tenant.id),
        &TenantPayload::default(),
    )
    .dedupe(format!(
        "backup:{}:{}",
        tenant.id,
        chrono::Utc::now().timestamp() / 60
    ));
    bjobs::enqueue(&mut conn, req).await?;
    au.log(&state, "settings.backup_run", None, json!({}))
        .await?;
    Ok(done(&ctx, BACK, "admin_settings.backup.queued"))
}

#[cfg(test)]
mod tests {
    use super::human_size;

    #[test]
    fn sizes_are_readable() {
        assert_eq!(human_size(900), "1 KB");
        assert_eq!(human_size(12 * 1024 * 1024 + 300_000), "12.3 MB");
        assert_eq!(human_size(3 * 1024 * 1024 * 1024), "3.00 GB");
    }
}
