-- 0061: the support bot's log.
--
-- `ticket_bot_runs`: one row per customer message the support bot looked at
-- (hos-web `support_bot`). The primary key makes a message handled at most
-- once, whatever the outcome: `replied` (answer sent to the customer),
-- `drafted` (answer left as a staff-only note), `failed` (no answer could be
-- produced), `pending` (claimed, generation running).

create table ticket_bot_runs (
    message_id  uuid primary key references ticket_messages (id) on delete cascade,
    tenant_id   uuid not null references tenants (id) on delete cascade,
    ticket_id   uuid not null references tickets (id) on delete cascade,
    outcome     text not null default 'pending'
                check (outcome in ('pending', 'replied', 'drafted', 'failed')),
    detail      text not null default '' check (length(detail) <= 600),
    created_at  timestamptz not null default now()
);
create index ticket_bot_runs_tenant_created_idx on ticket_bot_runs (tenant_id, created_at desc);
