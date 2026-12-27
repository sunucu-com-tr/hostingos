-- 0064: sign-in codes for new devices and SMS providers (`sms` category).
--
-- `login_codes`: the one-time code a half-authenticated session waits for;
-- gone with the session. `trusted_devices`: browsers that already passed a
-- code; the browser holds the token, only its SHA-256 is stored.

alter table integrations drop constraint if exists integrations_category_check;
alter table integrations add constraint integrations_category_check
    check (category in ('virt', 'panel', 'registrar', 'gateway', 'mail', 'ai', 'oauth', 'einvoice', 'storage', 'dns', 'sms'));

create table login_codes (
    session_id  uuid primary key references sessions (id) on delete cascade,
    tenant_id   uuid not null references tenants (id) on delete cascade,
    channel     text not null check (channel in ('sms', 'email')),
    code_hash   text not null,
    attempts    integer not null default 0,
    expires_at  timestamptz not null,
    created_at  timestamptz not null default now()
);

create table trusted_devices (
    id           uuid primary key default hf_uuid_v7(),
    tenant_id    uuid not null references tenants (id) on delete cascade,
    user_id      uuid not null references users (id) on delete cascade,
    token_hash   text not null,
    user_agent   text not null default '' check (length(user_agent) <= 512),
    ip           inet,
    expires_at   timestamptz not null,
    last_used_at timestamptz not null default now(),
    created_at   timestamptz not null default now(),
    unique (user_id, token_hash)
);
create index trusted_devices_token_idx on trusted_devices (tenant_id, token_hash);
create index trusted_devices_expires_idx on trusted_devices (expires_at);
