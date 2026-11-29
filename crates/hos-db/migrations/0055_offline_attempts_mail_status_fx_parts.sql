-- 0055: offline payment attempts, undelivered e-mails, per-part conversion.
--
-- * `payment_attempts.offline`: an attempt of an offline gateway (bank
--   transfer). There is at most one open (`started` / `pending`) offline
--   attempt per invoice and integration; showing the transfer details again
--   reuses it. It does not pin an amount or a rate (`fx_rate` stays null):
--   the amount is what staff record when the transfer arrives, and that
--   payment locks the rate. It is closed when the invoice is paid
--   (`succeeded` when a payment through that integration, or a bank
--   transfer payment without an integration, was recorded; otherwise the
--   new status `cancelled`) or cancelled.
--   Existing rows: attempts of `bank_transfer` integrations are marked
--   offline and lose their `fx_rate`; those of invoices that are no longer
--   open are closed as above; of several open ones per invoice and
--   integration only the newest stays open, the others are `cancelled`.
--   Card / redirect attempts are not touched.
-- * `email_log.status = 'undelivered'`: the message was rendered and logged
--   but not handed to any mail service (none is configured). Existing rows
--   marked `sent` by the log mailer (`provider_message_id` `log-…`) become
--   `undelivered` with that reason.
-- * `invoice_items.base_unit_parts`: the base-currency parts of a line's
--   unit price (a product and each of its configurable options) when they
--   are converted one by one (the unit price is the sum of the converted
--   parts, exactly as the order summary showed them). Null: the line
--   converts `base_unit_price` as one amount, as before. Existing rows stay
--   null.

-- payment attempts --------------------------------------------------------

alter table payment_attempts drop constraint payment_attempts_status_check;
alter table payment_attempts add constraint payment_attempts_status_check
    check (status in ('started', 'pending', 'succeeded', 'failed', 'cancelled'));

alter table payment_attempts add column offline boolean not null default false;

update payment_attempts a
   set offline = true, fx_rate = null
  from integrations g
 where g.tenant_id = a.tenant_id and g.id = a.integration_id and g.kind = 'bank_transfer';

update payment_attempts a
   set status = case
           when exists (select 1 from transactions x
                         where x.tenant_id = a.tenant_id and x.invoice_id = a.invoice_id
                           and x.kind = 'payment' and x.status = 'succeeded'
                           and (x.integration_id = a.integration_id
                                or (x.integration_id is null and x.gateway = 'bank_transfer')))
           then 'succeeded' else 'cancelled' end
  from invoices i
 where a.offline and a.status in ('started', 'pending')
   and i.tenant_id = a.tenant_id and i.id = a.invoice_id
   and i.status not in ('draft', 'unpaid', 'payment_pending', 'collections');

update payment_attempts a
   set status = 'cancelled'
 where a.offline and a.status in ('started', 'pending')
   and exists (select 1 from payment_attempts n
                where n.tenant_id = a.tenant_id and n.invoice_id = a.invoice_id
                  and n.integration_id is not distinct from a.integration_id
                  and n.offline and n.status in ('started', 'pending')
                  and (n.created_at, n.id) > (a.created_at, a.id));

create unique index payment_attempts_one_open_offline_idx
    on payment_attempts (tenant_id, invoice_id, integration_id)
    where offline and status in ('started', 'pending');

-- e-mail log ----------------------------------------------------------------

alter table email_log drop constraint email_log_status_check;
alter table email_log add constraint email_log_status_check
    check (status in ('queued', 'sent', 'failed', 'bounced', 'undelivered'));

update email_log
   set status = 'undelivered', sent_at = null,
       error = coalesce(error, 'no mail service is configured')
 where status = 'sent' and provider_message_id like 'log-%';

-- per-part conversion -------------------------------------------------------

alter table invoice_items add column base_unit_parts numeric(20, 6)[];
