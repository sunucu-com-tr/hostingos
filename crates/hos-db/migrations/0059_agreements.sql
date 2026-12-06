-- 0059: agreements signed electronically in the client area.
--
--   * agreements            — the editable document (draft text).
--   * agreement_versions    — an immutable copy made when the document is
--                             published, with its SHA-256 and, once a staff
--                             member signed it, the company's signature.
--   * agreement_signatures  — one client's signature of one version: who
--                             signed, when, from which address, and the hash
--                             of the text that was shown.
--
-- A published version and a signature are never changed or deleted by the
-- application; a new text is a new version that clients sign again.

create table agreements (
    id                  uuid primary key default hf_uuid_v7(),
    tenant_id           uuid not null references tenants (id) on delete cascade,
    slug                text not null check (slug ~ '^[a-z0-9]+(?:-[a-z0-9]+)*$' and length(slug) <= 100),
    title               text not null check (length(title) between 1 and 200),
    summary             text,
    -- Markdown; what the next published version is made of.
    body                text not null default '',
    status              text not null default 'draft' check (status in ('draft', 'published', 'archived')),
    -- Clients are asked to sign it (otherwise it is only shown).
    requires_signature  boolean not null default true,
    sort_order          integer not null default 0,
    created_at          timestamptz not null default now(),
    updated_at          timestamptz not null default now(),
    unique (tenant_id, id),
    unique (tenant_id, slug)
);

create table agreement_versions (
    id                    uuid primary key default hf_uuid_v7(),
    tenant_id             uuid not null references tenants (id) on delete cascade,
    agreement_id          uuid not null,
    version               integer not null check (version >= 1),
    title                 text not null,
    body                  text not null,
    body_sha256           text not null check (body_sha256 ~ '^[0-9a-f]{64}$'),
    published_at          timestamptz not null default now(),
    published_by          uuid references users (id) on delete set null,
    company_signed_at     timestamptz,
    company_signer_id     uuid references users (id) on delete set null,
    company_signer_name   text,
    company_signer_title  text,
    company_signer_ip     inet,
    unique (tenant_id, id),
    unique (agreement_id, version),
    constraint agreement_versions_agreement_fk foreign key (tenant_id, agreement_id)
        references agreements (tenant_id, id) on delete cascade
);

create table agreement_signatures (
    id              uuid primary key default hf_uuid_v7(),
    tenant_id       uuid not null references tenants (id) on delete cascade,
    version_id      uuid not null,
    client_id       uuid not null,
    user_id         uuid references users (id) on delete set null,
    signer_name     text not null check (length(signer_name) between 2 and 200),
    signer_title    text,
    signer_company  text,
    signer_email    text,
    ip              inet,
    user_agent      text,
    body_sha256     text not null check (body_sha256 ~ '^[0-9a-f]{64}$'),
    signed_at       timestamptz not null default now(),
    unique (version_id, client_id),
    constraint agreement_signatures_version_fk foreign key (tenant_id, version_id)
        references agreement_versions (tenant_id, id) on delete restrict,
    constraint agreement_signatures_client_fk foreign key (tenant_id, client_id)
        references clients (tenant_id, id) on delete cascade
);
create index agreement_signatures_client_idx on agreement_signatures (tenant_id, client_id, signed_at desc);
