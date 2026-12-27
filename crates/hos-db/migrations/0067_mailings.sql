-- 0067: e-mail to many clients at once.
--
-- `mailings`: a draft, sent once. The messages are ordinary `email_log` rows
-- with `related_type = 'mailing'`; the delivery report counts them.
-- `clients.unsubscribe_token`: the capability in the unsubscribe link of a
-- campaign (clears `marketing_opt_in`, nothing else).

create table mailings (
    id               uuid primary key default hf_uuid_v7(),
    tenant_id        uuid not null references tenants (id) on delete cascade,
    -- notice: about the service, to every chosen client;
    -- campaign: marketing, only to clients who opted in.
    kind             text not null check (kind in ('notice', 'campaign')),
    subject          text not null check (length(subject) between 1 and 200),
    body             text not null,
    audience         text not null check (audience in ('all', 'products', 'group')),
    product_ids      uuid[] not null default '{}',
    group_id         uuid references client_groups (id) on delete set null,
    status           text not null default 'draft' check (status in ('draft', 'sent')),
    recipient_count  integer not null default 0,
    created_by       uuid references users (id) on delete set null,
    sent_at          timestamptz,
    created_at       timestamptz not null default now(),
    updated_at       timestamptz not null default now()
);
create index mailings_tenant_created_idx on mailings (tenant_id, created_at desc);
create index email_log_mailing_idx on email_log (related_id) where related_type = 'mailing';

alter table clients add column unsubscribe_token uuid not null default gen_random_uuid();
create unique index clients_unsubscribe_token_idx on clients (unsubscribe_token);

select hf_attach_updated_at_triggers();
