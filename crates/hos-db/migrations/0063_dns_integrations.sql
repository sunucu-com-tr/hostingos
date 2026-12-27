-- Name servers HostingOS publishes reverse DNS records on (`dns` category).

alter table integrations drop constraint if exists integrations_category_check;
alter table integrations add constraint integrations_category_check
    check (category in ('virt', 'panel', 'registrar', 'gateway', 'mail', 'ai', 'oauth', 'einvoice', 'storage', 'dns'));

-- What the name server was last told; `ptr` is what it should say. Until now
-- the column was only a note, so existing values are not published.
alter table ip_addresses add column if not exists ptr_published text;
update ip_addresses set ptr_published = ptr where ptr is not null;
create index if not exists ip_addresses_ptr_pending_idx
    on ip_addresses (tenant_id) where ptr is distinct from ptr_published;
