-- 0062: the website chat assistant's conversations.
--
-- `chat_sessions`: one conversation of a visitor who is not signed in
-- (hos-web `visitor_chat`). The browser holds `<id>.<token>` in an HttpOnly
-- cookie; only the token's SHA-256 is stored. Contact details are whatever
-- the visitor wrote in the conversation. `pending_since` is set while an
-- answer is being generated.
--
-- `chat_messages`: the messages, oldest first by `created_at`.

create table chat_sessions (
    id              uuid primary key,
    tenant_id       uuid not null references tenants (id) on delete cascade,
    token_hash      text not null,
    locale          text not null default 'tr',
    visitor_name    text not null default '' check (length(visitor_name) <= 120),
    visitor_email   text not null default '' check (length(visitor_email) <= 254),
    visitor_phone   text not null default '' check (length(visitor_phone) <= 40),
    first_page      text not null default '' check (length(first_page) <= 300),
    ip              inet,
    user_agent      text not null default '' check (length(user_agent) <= 300),
    visitor_messages integer not null default 0,
    wants_human     boolean not null default false,
    pending_since   timestamptz,
    seen_at         timestamptz,
    created_at      timestamptz not null default now(),
    last_message_at timestamptz not null default now()
);
create index chat_sessions_tenant_last_idx on chat_sessions (tenant_id, last_message_at desc);

create table chat_messages (
    id          uuid primary key,
    session_id  uuid not null references chat_sessions (id) on delete cascade,
    tenant_id   uuid not null references tenants (id) on delete cascade,
    role        text not null check (role in ('visitor', 'bot')),
    body        text not null check (length(body) <= 8000),
    created_at  timestamptz not null default now()
);
create index chat_messages_session_idx on chat_messages (session_id, created_at);
create index chat_messages_tenant_created_idx on chat_messages (tenant_id, created_at desc);
