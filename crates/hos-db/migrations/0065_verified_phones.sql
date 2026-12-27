-- 0065: mobile numbers confirmed by SMS (`security.client_2fa_required`).
--
-- `users.phone_verified_at`: `users.phone` received a code the user entered;
-- sign-in codes then go to that number only. `login_codes.address`: where a
-- code was sent. `phone_codes`: a number waiting for its first code.

alter table users add column phone_verified_at timestamptz;
alter table login_codes add column address text not null default '';

create table phone_codes (
    user_id     uuid primary key references users (id) on delete cascade,
    tenant_id   uuid not null references tenants (id) on delete cascade,
    phone       text not null,
    code_hash   text not null,
    attempts    integer not null default 0,
    expires_at  timestamptz not null,
    created_at  timestamptz not null default now()
);
