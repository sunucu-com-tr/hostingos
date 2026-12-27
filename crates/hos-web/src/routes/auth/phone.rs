//! `/auth/phone`: the client confirms a mobile number with an SMS code.
//!
//! When clients need a second step (`security.client_2fa_required`), this is
//! also where a signed-in client without one lands: a confirmed number or an
//! authenticator app opens the client area. A confirmed number receives the
//! sign-in codes from then on, and the e-mail choice is gone.

use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{Duration, Utc};
use hos_core::crypto;
use hos_core::domain::UserKind;
use hos_db::repo::identity;
use http::StatusCode;
use serde::Deserialize;
use serde_json::json;

use super::login_code::{self, CODE_MINUTES, Channel, MAX_ATTEMPTS, masked};
use crate::error::{AppError, AppResult};
use crate::extract::{ClientIp, CurrentUser};
use crate::flash::{self, SetFlash};
use crate::forms::FormErrors;
use crate::state::{AppState, check_rate};
use crate::tenant::Tenant;
use crate::view::{PageCtx, render_status};

const PATH: &str = "/auth/phone";

#[derive(Template)]
#[template(path = "auth/phone.html")]
struct PhonePage {
    ctx: PageCtx,
    /// The client area stays closed until this is done.
    required: bool,
    /// Text messages can be sent at all.
    sms: bool,
    /// The number confirmed earlier, masked.
    current: Option<String>,
    /// A code is on its way to this number (masked).
    waiting: Option<String>,
    phone: String,
    has_password: bool,
    totp: bool,
    errors: FormErrors,
}
crate::page!(PhonePage);

/// Asks for the number (or for the code when one was sent).
#[derive(Debug, Default, Deserialize)]
pub(super) struct PhoneForm {
    #[serde(default)]
    phone: String,
    #[serde(default)]
    password: String,
}

/// The code field.
#[derive(Debug, Default, Deserialize)]
pub(super) struct CodeForm {
    #[serde(default)]
    code: String,
}

/// Only the account holder, and only clients: staff use an authenticator app.
fn check(current: &CurrentUser) -> AppResult<()> {
    if !current.session.may_change_credentials() {
        return Err(AppError::forbidden(
            "sign-in changes are disabled while impersonating",
        ));
    }
    if current.user.kind != UserKind::Client {
        return Err(AppError::NotFound);
    }
    Ok(())
}

async fn page(
    state: &AppState,
    tenant: &Tenant,
    current: &CurrentUser,
    mut ctx: PageCtx,
    phone: Option<String>,
    errors: FormErrors,
) -> AppResult<Response> {
    let user = &current.user;
    let title = ctx.t("auth.phone.title");
    ctx.set_title(title);
    let waiting = identity::phone_code(&state.pool, tenant.id, user.id)
        .await?
        .map(|p| masked(Channel::Sms, &p));
    let known = match phone {
        Some(p) => p,
        None => identity::login_phone(&state.pool, tenant.id, user.id)
            .await?
            .unwrap_or_default(),
    };
    let status = if errors.any() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    render_status(
        status,
        &PhonePage {
            required: current.session.mfa_setup_required,
            sms: login_code::sms_provider(state, tenant).await.is_some(),
            current: user
                .phone_verified_at
                .and(user.phone.as_deref())
                .map(|p| masked(Channel::Sms, p)),
            waiting,
            phone: known,
            has_password: user.password_hash.is_some(),
            totp: user.totp_enabled,
            errors,
            ctx,
        },
    )
}

/// Where to continue afterwards.
#[derive(Debug, Default, Deserialize)]
pub(super) struct NextQuery {
    next: Option<String>,
}

/// The page the client wanted before being sent here (kept in the session, so
/// it survives the code form and the authenticator setup), else the panel.
pub(super) fn destination(ctx: &PageCtx, current: &CurrentUser) -> String {
    let next = current.session.data.get("next").and_then(|v| v.as_str());
    super::landing(ctx, &current.user, super::safe_next(next).as_deref())
}

/// `GET /auth/phone`.
pub(super) async fn form(
    State(state): State<AppState>,
    tenant: Tenant,
    current: CurrentUser,
    Query(q): Query<NextQuery>,
    ctx: PageCtx,
) -> AppResult<Response> {
    check(&current)?;
    if let Some(next) = super::safe_next(q.next.as_deref())
        && let Some(mut data) = current.session.data.as_object().cloned()
    {
        data.insert("next".into(), json!(next));
        identity::set_session_data(&state.pool, current.session.id, &data.into()).await?;
    }
    page(&state, &tenant, &current, ctx, None, FormErrors::default()).await
}

/// `POST /auth/phone`: sends a code to the number.
pub(super) async fn submit(
    State(state): State<AppState>,
    tenant: Tenant,
    ip: ClientIp,
    current: CurrentUser,
    ctx: PageCtx,
    Form(form): Form<PhoneForm>,
) -> AppResult<Response> {
    check(&current)?;
    check_rate(&state.limits.two_factor, &ip.key("phone"))?;
    let user = &current.user;
    let mut errors = FormErrors::default();
    // Replacing a confirmed number: an open session alone is not enough.
    if user.phone_verified_at.is_some() && user.password_hash.is_none() {
        errors.add("phone", ctx.t("auth.phone.password_first"));
    }
    if user.phone_verified_at.is_some()
        && let Some(hash) = user.password_hash.clone()
    {
        let password = form.password.clone();
        let ok = tokio::task::spawn_blocking(move || {
            hos_auth::password::verify_user_password(&password, Some(&hash))
        })
        .await?;
        if !ok {
            errors.add("password", ctx.t("auth.two_factor.confirm_failed"));
        }
    }
    let provider = login_code::sms_provider(&state, &tenant).await;
    let number = provider.as_ref().and_then(|p| p.recipient(&form.phone));
    if number.is_none() {
        errors.add("phone", ctx.t("auth.phone.invalid"));
    }
    let (Some(provider), Some(number), false) = (provider, number, errors.any()) else {
        return page(&state, &tenant, &current, ctx, Some(form.phone), errors).await;
    };
    // Per user and per number, so nobody can be flooded with messages.
    if !login_code::may_send(&state, user) || !login_code::may_text(&state, &tenant, &number) {
        errors.add("phone", ctx.t("auth.login_code.wait"));
        return page(&state, &tenant, &current, ctx, Some(form.phone), errors).await;
    }
    let code = login_code::new_code();
    identity::put_phone_code(
        &state.pool,
        tenant.id,
        user.id,
        &number,
        &login_code::scoped_hash(user.id.as_uuid(), &code),
        Utc::now() + Duration::minutes(CODE_MINUTES),
    )
    .await?;
    let text = login_code::sms_text(&tenant, &ctx, &code);
    if let Err(e) = provider.send_code(&number, &text).await {
        tracing::error!(error = %e, user = %user.id, "confirmation code by SMS failed");
        identity::drop_phone_code(&state.pool, tenant.id, user.id).await?;
        errors.add("phone", ctx.t("auth.phone.failed"));
        return page(&state, &tenant, &current, ctx, Some(form.phone), errors).await;
    }
    Ok(Redirect::to(&ctx.url(PATH)).into_response())
}

/// `POST /auth/phone/code`: confirms the number.
pub(super) async fn confirm(
    State(state): State<AppState>,
    tenant: Tenant,
    ip: ClientIp,
    current: CurrentUser,
    ctx: PageCtx,
    Form(form): Form<CodeForm>,
) -> AppResult<Response> {
    check(&current)?;
    let user = &current.user;
    check_rate(&state.limits.two_factor, &ip.key("phone-code"))?;
    check_rate(&state.limits.two_factor, &format!("phone-user:{}", user.id))?;
    let code: String = form.code.chars().filter(|c| !c.is_whitespace()).collect();
    let tried = identity::try_phone_code(&state.pool, tenant.id, user.id, MAX_ATTEMPTS).await?;
    let number = tried.and_then(|(phone, hash)| {
        crypto::constant_time_eq(
            hash.as_bytes(),
            login_code::scoped_hash(user.id.as_uuid(), &code).as_bytes(),
        )
        .then_some(phone)
    });
    let Some(number) = number else {
        let mut errors = FormErrors::default();
        errors.add("code", ctx.t("auth.two_factor.invalid"));
        return page(&state, &tenant, &current, ctx, None, errors).await;
    };
    let replaced = user.phone_verified_at.is_some() && user.phone.as_deref() != Some(&*number);
    identity::set_verified_phone(&state.pool, tenant.id, user.id, &number).await?;
    if replaced {
        let mut to = crate::mail::Recipient::new(user.email.clone(), Some(user.display_name()));
        to.user_id = Some(user.id);
        crate::mail::send_email_logged(
            &state,
            &tenant,
            hos_mail::defaults::keys::PHONE_CHANGED,
            user.locale,
            &to,
            json!({
                "phone": masked(Channel::Sms, &number),
                "request": { "ip": ip.0.to_string() },
            }),
        )
        .await;
    }
    let target = if current.session.mfa_setup_required {
        destination(&ctx, &current)
    } else {
        ctx.url("/client/account/security")
    };
    Ok(flash::redirect(
        &target,
        SetFlash::success(ctx.t("auth.phone.done")),
    ))
}

/// `POST /auth/phone/cancel`: another number instead.
pub(super) async fn cancel(
    State(state): State<AppState>,
    tenant: Tenant,
    current: CurrentUser,
    ctx: PageCtx,
) -> AppResult<Response> {
    check(&current)?;
    identity::drop_phone_code(&state.pool, tenant.id, current.user.id).await?;
    Ok(Redirect::to(&ctx.url(PATH)).into_response())
}
