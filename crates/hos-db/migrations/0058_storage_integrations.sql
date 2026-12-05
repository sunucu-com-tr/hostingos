-- Object storage integrations (`storage` category): S3-compatible stores on
-- which object-storage services are provisioned as accounts.

alter table integrations drop constraint if exists integrations_category_check;
alter table integrations add constraint integrations_category_check
    check (category in ('virt', 'panel', 'registrar', 'gateway', 'mail', 'ai', 'oauth', 'einvoice', 'storage'));
