//! Sign-in codes for new devices (`security.login_code`).
//!
//! A correct password from a browser that has not passed a code before opens
//! only a half-authenticated session; a six-digit code sent by SMS (when an
//! `sms` integration reaches the user's number) or e-mail completes it on
//! `/auth/2fa`. Users with an authenticator app are asked for that instead,
//! always; sign-ins that prove the mailbox (Google / GitHub, invitations,
//! registration) need no code.
//!
//! With `security.client_2fa_required` clients need a confirmed mobile number
//! or an authenticator app ([`super::phone`]). A confirmed number then gets a
//! code for every new device, Google / GitHub included, and e-mail is only
//! used when the SMS provider fails.
//!
//! * The code lives five minutes and five tries, is stored hashed and goes
//!   with the session. At most five are sent per user, and per number, in 15
//!   minutes, and 300 text messages per company and day.
//! * "Do not ask again on this device" keeps a random token in an HttpOnly
//!   cookie for 30 days (`trusted_devices`). Changing the password or signing
//!   out the other sessions forgets every device.
//! * Without a working way to deliver a code (no mail service, no SMS
//!   provider) sign-in stays as it was, so nobody is locked out.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::response::{IntoResponse, Redirect, Response};
use chrono::{Duration, Utc};
use hos_auth::ratelimit::RateDecision;
use hos_auth::session::{CookieAttributes, build_cookie, hash_session_token};
use hos_core::crypto;
use hos_core::domain::UserKind;
use hos_core::ids::SessionId;
use hos_db::repo::identity::{self, UserRow};
use http::header::SET_COOKIE;
use http::{HeaderMap, StatusCode};
use serde::Deserialize;
use serde_json::json;

use super::two_factor::complete;
use crate::error::{AppError, AppResult};
use crate::extract::{ClientIp, MaybeUser, UserAgent};
use crate::flash::{self, SetFlash};
use crate::forms::{self, FormErrors};
use crate::session::{self, SessionInfo};
use crate::state::{AppState, check_rate};
use crate::tenant::Tenant;
use crate::view::{PageCtx, render_status};

pub(super) const CODE_MINUTES: i64 = 5;
pub(super) const MAX_ATTEMPTS: i32 = 5;
const DEVICE_DAYS: i64 = 30;
const COOKIE: &str = "hos_device";
const COOKIE_SECURE: &str = "__Host-hos_device";

/// How a code is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    /// Text message.
    Sms,
    /// E-mail.
    Email,
}

impl Channel {
    fn as_str(self) -> &'static str {
        match self {
            Self::Sms => "sms",
            Self::Email => "email",
        }
    }
}

fn cookie_name(state: &AppState) -> &'static str {
    if state.sessions.secure {
        COOKIE_SECURE
    } else {
        COOKIE
    }
}

/// The trusted-device token the browser sent.
pub fn device_token(state: &AppState, headers: &HeaderMap) -> Option<String> {
    session::token_from_headers(headers, cookie_name(state)).map(str::to_owned)
}

/// `login_codes.code_hash`; bound to the session the code was made for.
pub fn code_hash(session_id: SessionId, code: &str) -> String {
    scoped_hash(session_id.as_uuid(), code)
}

/// Hash of a code that is only good for `scope` (a session or a user).
pub fn scoped_hash(scope: &uuid::Uuid, code: &str) -> String {
    crypto::hash_token(&format!("{scope}:{code}"))
}

/// The message with the code. The provider limits the length; the code must
/// never be cut off.
pub(super) fn sms_text(tenant: &Tenant, ctx: &PageCtx, code: &str) -> String {
    let company: String = tenant.display_name().chars().take(40).collect();
    ctx.tv2("auth.login_code.sms", "company", company, "code", code)
}

pub(super) fn new_code() -> String {
    format!(
        "{:06}",
        u64::from_le_bytes(crypto::random_bytes::<8>()) % 1_000_000
    )
}

/// `+90 *** *** 45 67`, `ay***@example.com`.
pub(super) fn masked(channel: Channel, address: &str) -> String {
    match channel {
        Channel::Sms => {
            let tail: String = address
                .chars()
                .skip(address.len().saturating_sub(4))
                .collect();
            let (a, b) = tail.split_at(tail.len() / 2);
            format!("*** *** {a} {b}")
        }
        Channel::Email => {
            let (local, domain) = address.split_once('@').unwrap_or((address, ""));
            let shown = if local.chars().count() > 3 { 2 } else { 1 };
            format!(
                "{}***@{domain}",
                local.chars().take(shown).collect::<String>()
            )
        }
    }
}

/// The SMS provider, if there is a working one.
pub(super) async fn sms_provider(
    state: &AppState,
    tenant: &Tenant,
) -> Option<std::sync::Arc<dyn hos_core::integrations::SmsSender>> {
    match state.billing.registry().sms(tenant.id).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "loading the SMS provider failed");
            None
        }
    }
}

/// Whether the user may not choose e-mail: clients need a second step and
/// this one confirmed a mobile number.
async fn sms_only(state: &AppState, tenant: &Tenant, user: &UserRow) -> AppResult<bool> {
    Ok(user.kind == UserKind::Client
        && user.phone_verified_at.is_some()
        && crate::routes::admin::settings::security::policy(state, tenant.id)
            .await?
            .client_2fa_required)
}

/// The SMS provider and the user's number, when it can reach that number.
async fn sms_route(
    state: &AppState,
    tenant: &Tenant,
    user: &UserRow,
) -> AppResult<(
    bool,
    Option<(
        std::sync::Arc<dyn hos_core::integrations::SmsSender>,
        String,
    )>,
)> {
    let Some(provider) = sms_provider(state, tenant).await else {
        return Ok((false, None));
    };
    let phone = identity::login_phone(&state.pool, tenant.id, user.id).await?;
    let number = phone.and_then(|p| provider.recipient(&p));
    Ok((true, number.map(|n| (provider, n))))
}

/// Whether a sign-in of `user` from this browser needs a code. `mailbox`: it
/// was proven by an e-mail account instead of a password.
pub async fn required(
    state: &AppState,
    tenant: &Tenant,
    user: &UserRow,
    device: Option<&str>,
    mailbox: bool,
) -> AppResult<bool> {
    let policy = crate::routes::admin::settings::security::policy(state, tenant.id).await?;
    let wanted = if mailbox {
        sms_only(state, tenant, user).await?
    } else {
        policy.login_code || (policy.client_2fa_required && user.kind == UserKind::Client)
    };
    if !wanted || crate::demo::lockout_exempt(state, &tenant.slug, &user.email) {
        return Ok(false);
    }
    if let Some(token) = device
        && identity::use_trusted_device(&state.pool, tenant.id, user.id, &hash_session_token(token))
            .await?
    {
        return Ok(false);
    }
    if state.billing.registry().mail_delivers(tenant.id).await
        || sms_route(state, tenant, user).await?.1.is_some()
    {
        return Ok(true);
    }
    tracing::warn!("sign-in codes are on, but there is no way to deliver one");
    Ok(false)
}

/// Takes one of the user's codes from the allowance (`false`: used up).
pub fn may_send(state: &AppState, user: &UserRow) -> bool {
    matches!(
        state.limits.login_code.check(&format!("code:{}", user.id)),
        RateDecision::Allowed { .. }
    )
}

/// Makes a code for the half-authenticated session and sends it: by SMS when
/// possible, unless e-mail was asked for; by e-mail when the SMS fails.
pub async fn send(
    state: &AppState,
    tenant: &Tenant,
    ctx: &PageCtx,
    user: &UserRow,
    session_id: SessionId,
    ip: ClientIp,
    by_email: bool,
) -> AppResult<()> {
    let code = new_code();
    let store = async |channel: Channel, address: &str| {
        identity::put_login_code(
            &state.pool,
            tenant.id,
            session_id,
            channel.as_str(),
            address,
            &code_hash(session_id, &code),
            Utc::now() + Duration::minutes(CODE_MINUTES),
        )
        .await
    };
    let by_email = by_email && !sms_only(state, tenant, user).await?;
    if !by_email
        && let (_, Some((provider, number))) = sms_route(state, tenant, user).await?
        && may_text(state, tenant, &number)
    {
        store(Channel::Sms, &number).await?;
        let text = sms_text(tenant, ctx, &code);
        match provider.send_code(&number, &text).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                tracing::error!(error = %e, user = %user.id, "sign-in code by SMS failed, sending it by e-mail");
            }
        }
    }
    store(Channel::Email, &user.email).await?;
    let mut to = crate::mail::Recipient::new(user.email.clone(), Some(user.display_name()));
    to.user_id = Some(user.id);
    crate::mail::send_email(
        state,
        tenant,
        hos_mail::defaults::keys::LOGIN_CODE,
        user.locale,
        &to,
        // `otp` is a secret key: `email_log` keeps it redacted.
        json!({
            "otp": code,
            "expires_in_minutes": CODE_MINUTES,
            "request": { "ip": ip.0.to_string() },
        }),
    )
    .await
}

/// Takes one text message from the allowance of a number (whichever account
/// asks) and of the company, so nobody can flood a phone or use up the
/// message credit. `false`: used up, the code goes by e-mail.
pub(super) fn may_text(state: &AppState, tenant: &Tenant, number: &str) -> bool {
    let allowed = |limiter: &hos_auth::ratelimit::RateLimiter, key: String| {
        matches!(limiter.check(&key), RateDecision::Allowed { .. })
    };
    let ok = allowed(
        &state.limits.login_code,
        format!("phone:{}:{number}", tenant.id),
    ) && allowed(&state.limits.sms_daily, tenant.id.to_string());
    if !ok {
        tracing::warn!(tenant = %tenant.slug, "sign-in code not sent by SMS: limit reached");
    }
    ok
}

#[derive(Template)]
#[template(path = "auth/login_code.html")]
struct CodePage {
    ctx: PageCtx,
    /// Sent by SMS (else by e-mail).
    by_sms: bool,
    address: String,
    /// The other channel can be used too.
    other: bool,
    /// Text messages are available, but the account has no usable number.
    add_phone: bool,
    trust: bool,
    errors: FormErrors,
}
crate::page!(CodePage);

/// The code form of a half-authenticated session.
pub(super) async fn page(
    state: &AppState,
    tenant: &Tenant,
    mut ctx: PageCtx,
    pending: &SessionInfo,
    user: &UserRow,
    trust: bool,
    errors: FormErrors,
) -> AppResult<Response> {
    let Some(row) = identity::login_code(&state.pool, tenant.id, pending.id).await? else {
        return restart(state, &ctx, pending, "auth.login_code.expired").await;
    };
    let title = ctx.t("auth.login_code.title");
    ctx.set_title(title);
    let (sms_on, route) = sms_route(state, tenant, user).await?;
    let by_sms = row.channel == Channel::Sms.as_str();
    let address = masked(
        if by_sms { Channel::Sms } else { Channel::Email },
        &row.address,
    );
    let sms_only = sms_only(state, tenant, user).await?;
    let status = if errors.any() {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    render_status(
        status,
        &CodePage {
            by_sms,
            address,
            other: (by_sms && !sms_only) || (!by_sms && route.is_some()),
            add_phone: sms_on && route.is_none() && user.kind == UserKind::Client,
            trust,
            errors,
            ctx,
        },
    )
}

/// Ends the half-authenticated session; the user signs in again.
async fn restart(
    state: &AppState,
    ctx: &PageCtx,
    pending: &SessionInfo,
    key: &str,
) -> AppResult<Response> {
    let clear = session::end_session(state, pending).await?;
    let mut res = flash::redirect(&ctx.url("/auth/login"), SetFlash::error(ctx.t(key)));
    if let Ok(v) = http::HeaderValue::from_str(&clear) {
        res.headers_mut().append(SET_COOKIE, v);
    }
    Ok(res)
}

/// Checks the entered code and completes the sign-in.
#[allow(clippy::too_many_arguments)]
pub(super) async fn verify(
    state: &AppState,
    tenant: &Tenant,
    ctx: PageCtx,
    ip: ClientIp,
    ua: &UserAgent,
    headers: &HeaderMap,
    pending: &SessionInfo,
    user: &UserRow,
    code: &str,
    trust: bool,
) -> AppResult<Response> {
    let code: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(row) = identity::login_code(&state.pool, tenant.id, pending.id).await? else {
        return restart(state, &ctx, pending, "auth.login_code.expired").await;
    };
    let expected =
        identity::try_login_code(&state.pool, tenant.id, pending.id, MAX_ATTEMPTS).await?;
    let ok = expected.is_some_and(|h| {
        crypto::constant_time_eq(h.as_bytes(), code_hash(pending.id, &code).as_bytes())
    });
    if !ok {
        let mut errors = FormErrors::default();
        let key = if row.expires_at <= Utc::now() || row.attempts + 1 >= MAX_ATTEMPTS {
            "auth.login_code.used_up"
        } else {
            "auth.two_factor.invalid"
        };
        errors.add("code", ctx.t(key));
        return page(state, tenant, ctx, pending, user, trust, errors).await;
    }
    let mut res = complete(state, tenant, &ctx, ip, ua, pending, user).await?;
    if trust {
        let cookie = trust_device(state, tenant, user, ip, ua, headers).await?;
        if let Ok(v) = http::HeaderValue::from_str(&cookie) {
            res.headers_mut().append(SET_COOKIE, v);
        }
    }
    if row.channel == Channel::Sms.as_str() {
        // The number is the user's: no separate confirmation needed.
        if user.kind == UserKind::Client && user.phone_verified_at.is_none() {
            identity::set_verified_phone(&state.pool, tenant.id, user.id, &row.address).await?;
        }
        // Signed in without the mailbox being involved: tell its owner.
        let mut to = crate::mail::Recipient::new(user.email.clone(), Some(user.display_name()));
        to.user_id = Some(user.id);
        crate::mail::send_email_logged(
            state,
            tenant,
            hos_mail::defaults::keys::NEW_SIGN_IN,
            user.locale,
            &to,
            json!({
                "request": { "ip": ip.0.to_string() },
                "action_url": format!("{}{}", ctx.origin, ctx.url("/auth/forgot")),
            }),
        )
        .await;
    }
    Ok(res)
}

async fn trust_device(
    state: &AppState,
    tenant: &Tenant,
    user: &UserRow,
    ip: ClientIp,
    ua: &UserAgent,
    headers: &HeaderMap,
) -> AppResult<String> {
    let now = Utc::now();
    // Always a new token, so that one copied from this browser earlier is
    // worthless; other accounts of the browser keep their trust under it.
    let token = crypto::generate_token();
    if let Some(old) = device_token(state, headers) {
        identity::rotate_device_token(
            &state.pool,
            tenant.id,
            &hash_session_token(&old),
            &hash_session_token(&token),
        )
        .await?;
    }
    identity::trust_device(
        &state.pool,
        tenant.id,
        user.id,
        &hash_session_token(&token),
        ua.0.as_deref().unwrap_or_default(),
        Some(ip.0),
        now + Duration::days(DEVICE_DAYS),
    )
    .await?;
    Ok(build_cookie(
        cookie_name(state),
        &token,
        &CookieAttributes {
            secure: state.sessions.secure,
            max_age_secs: Some(Duration::days(DEVICE_DAYS).num_seconds()),
            ..CookieAttributes::default()
        },
        now,
    ))
}

/// Which channel the new code should use.
#[derive(Debug, Default, Deserialize)]
pub(super) struct ResendForm {
    #[serde(default)]
    channel: String,
}

/// `POST /auth/2fa/resend`.
pub(super) async fn resend(
    State(state): State<AppState>,
    tenant: Tenant,
    ip: ClientIp,
    user: MaybeUser,
    ctx: PageCtx,
    Form(form): Form<ResendForm>,
) -> AppResult<Response> {
    let Some(pending) = user.0.as_ref().filter(|s| s.mfa_pending) else {
        return Ok(Redirect::to(&ctx.url("/auth/login")).into_response());
    };
    let account = pending.user.as_ref().ok_or(AppError::Unauthorized)?;
    let back = ctx.url("/auth/2fa");
    // Only a session that already waits for a code gets another one.
    if account.totp_enabled
        || identity::login_code(&state.pool, tenant.id, pending.id)
            .await?
            .is_none()
    {
        return Ok(Redirect::to(&back).into_response());
    }
    check_rate(&state.limits.two_factor, &ip.key("2fa-resend"))?;
    if !may_send(&state, account) {
        return Ok(flash::redirect(
            &back,
            SetFlash::error(ctx.t("auth.login_code.wait")),
        ));
    }
    let by_email = form.channel == Channel::Email.as_str();
    send(&state, &tenant, &ctx, account, pending.id, ip, by_email).await?;
    Ok(flash::redirect(
        &back,
        SetFlash::success(ctx.t("auth.login_code.sent")),
    ))
}

/// Checkbox of the code form.
pub(super) fn trusted(raw: Option<&str>) -> bool {
    forms::checked(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_have_six_digits_and_belong_to_one_session() {
        for _ in 0..50 {
            let c = new_code();
            assert!(c.len() == 6 && c.bytes().all(|b| b.is_ascii_digit()), "{c}");
        }
        let (a, b) = (SessionId::new(), SessionId::new());
        assert_ne!(code_hash(a, "123456"), code_hash(b, "123456"));
    }

    #[test]
    fn addresses_are_masked() {
        assert_eq!(masked(Channel::Sms, "+905321234567"), "*** *** 45 67");
        assert_eq!(
            masked(Channel::Email, "ayse@example.com"),
            "ay***@example.com"
        );
        assert_eq!(masked(Channel::Email, "ab@example.com"), "a***@example.com");
    }
}
