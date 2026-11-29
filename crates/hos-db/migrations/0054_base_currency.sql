-- 0054: one base currency, every other currency derived from it.
--
-- Prices are entered only in the base currency: the company's default
-- currency (`currencies.is_default`; without currency rows,
-- `tenants.default_currency`). An amount in another currency is
--
--     round(base × exchange_rate × (1 + margin_percent / 100))
--
-- (hos-core `fx::FxRate`), never a price of its own.
--
-- * `currencies`: where the rate comes from (`manual`, or `tcmb`: the
--   Central Bank of Türkiye "döviz satış" rate, refreshed by the
--   `exchange_rates` task), the margin, and the time / outcome of the last
--   update. The default currency keeps rate 1. Other currencies the central
--   bank publishes (cross rates through TRY) switch to `tcmb`; the rest stay
--   `manual` with their current rate.
-- * `currency_price_archive`: every price row in a currency other than the
--   base one is moved here from `product_pricing`, `product_addon_pricing`,
--   `config_option_pricing` and `tld_pricing`. Nothing reads them any more;
--   they are kept so that `hostingos currency set-base` can make one of those
--   currencies the base currency with its own prices. Base prices are not
--   touched.
-- * `invoices.base_currency` / `fx_rate` / `fx_locked_at`,
--   `invoice_items.base_unit_price`: an open invoice of a client in another
--   currency keeps its lines in the base currency and follows the rate until
--   it is locked (payment, e-invoice). Existing invoices are left exactly as
--   they are (no base amounts: their amounts stay fixed).
-- * `payment_attempts.fx_rate`: the factor a payment attempt's amount was
--   computed with; the gateway result settles at that rate.
-- * `services.base_recurring_amount` / `base_list_recurring_amount`,
--   `service_addons.base_recurring_amount`, `domains.base_recurring_amount`,
--   `service_upgrades.base_new_recurring_amount`: renewal prices in the base
--   currency. Existing rows stay null: a service in the base currency renews
--   at its `recurring_amount` as before, one in another currency keeps its
--   fixed amount.
--
-- Rows of `invoices`, `services` and the other billing tables are not
-- updated by this migration.

create temporary table fx_base_0054 as
select t.id as tenant_id,
       coalesce((select c.code from currencies c where c.tenant_id = t.id and c.is_default),
                t.default_currency) as code
  from tenants t;

-- A company with currencies but none marked default: the one matching
-- `tenants.default_currency` (else the first) becomes the default.
update currencies c
   set is_default = true
 where c.id in (
     select distinct on (x.tenant_id) x.id
       from currencies x
       join tenants t on t.id = x.tenant_id
      where not exists (select 1 from currencies d where d.tenant_id = x.tenant_id and d.is_default)
      order by x.tenant_id, (x.code = t.default_currency) desc, x.sort_order, x.code);

update fx_base_0054 b
   set code = c.code
  from currencies c
 where c.tenant_id = b.tenant_id and c.is_default;

-- ---------------------------------------------------------------------------
-- currencies
-- ---------------------------------------------------------------------------

alter table currencies
    add column rate_source     text not null default 'manual' check (rate_source in ('manual', 'tcmb')),
    add column margin_percent  numeric(9, 4) not null default 0
                               check (margin_percent >= 0 and margin_percent <= 100),
    -- When `exchange_rate` was last set (by staff or by a successful check
    -- that found a new rate).
    add column rate_updated_at timestamptz,
    -- Last successful check against the rate source (`tcmb`).
    add column rate_checked_at timestamptz,
    -- Last failed check (kept until the next success).
    add column rate_error      text,
    add column rate_error_at   timestamptz;

-- Rates are relative to the default currency, whose own rate is 1.
update currencies c
   set exchange_rate = round(c.exchange_rate / d.exchange_rate, 10)
  from currencies d
 where d.tenant_id = c.tenant_id and d.is_default and d.exchange_rate <> 1;

update currencies set rate_updated_at = updated_at;

-- Codes with a "döviz satış" rate in the central bank's daily bulletin
-- (https://www.tcmb.gov.tr/kurlar/today.xml), plus the lira itself.
update currencies c
   set rate_source = 'tcmb'
  from fx_base_0054 b
 where b.tenant_id = c.tenant_id
   and not c.is_default
   and c.code = any (array['TRY', 'USD', 'AUD', 'DKK', 'EUR', 'GBP', 'CHF', 'SEK', 'CAD', 'KWD',
                           'NOK', 'SAR', 'JPY', 'RON', 'RUB', 'CNY', 'PKR', 'QAR', 'KRW', 'AZN',
                           'AED', 'KZT'])
   and b.code = any (array['TRY', 'USD', 'AUD', 'DKK', 'EUR', 'GBP', 'CHF', 'SEK', 'CAD', 'KWD',
                           'NOK', 'SAR', 'JPY', 'RON', 'RUB', 'CNY', 'PKR', 'QAR', 'KRW', 'AZN',
                           'AED', 'KZT']);

-- ---------------------------------------------------------------------------
-- secondary-currency prices → archive
-- ---------------------------------------------------------------------------

create table currency_price_archive (
    id             uuid primary key default hf_uuid_v7(),
    tenant_id      uuid not null references tenants (id) on delete cascade,
    kind           text not null check (kind in ('product', 'addon', 'option_value', 'tld')),
    -- products.id / product_addons.id / config_option_values.id / tlds.id
    item_id        uuid not null,
    currency       text not null check (currency ~ '^[A-Z]{3}$'),
    -- product / addon / option value prices
    billing_cycle  text,
    -- TLD prices
    action         text,
    years          smallint,
    price          numeric(20, 6) not null,
    setup_fee      numeric(20, 6) not null default 0,
    is_enabled     boolean not null default true,
    archived_at    timestamptz not null default now()
);
create index currency_price_archive_tenant_idx on currency_price_archive (tenant_id, currency, kind);

insert into currency_price_archive (tenant_id, kind, item_id, currency, billing_cycle, price, setup_fee, is_enabled)
select p.tenant_id, 'product', p.product_id, p.currency, p.billing_cycle, p.price, p.setup_fee, p.is_enabled
  from product_pricing p
  join fx_base_0054 b on b.tenant_id = p.tenant_id
 where p.currency <> b.code;
delete from product_pricing p
 using fx_base_0054 b
 where b.tenant_id = p.tenant_id and p.currency <> b.code;

insert into currency_price_archive (tenant_id, kind, item_id, currency, billing_cycle, price, setup_fee)
select p.tenant_id, 'addon', p.addon_id, p.currency, p.billing_cycle, p.price, p.setup_fee
  from product_addon_pricing p
  join fx_base_0054 b on b.tenant_id = p.tenant_id
 where p.currency <> b.code;
delete from product_addon_pricing p
 using fx_base_0054 b
 where b.tenant_id = p.tenant_id and p.currency <> b.code;

insert into currency_price_archive (tenant_id, kind, item_id, currency, billing_cycle, price, setup_fee)
select p.tenant_id, 'option_value', p.value_id, p.currency, p.billing_cycle, p.price, p.setup_fee
  from config_option_pricing p
  join fx_base_0054 b on b.tenant_id = p.tenant_id
 where p.currency <> b.code;
delete from config_option_pricing p
 using fx_base_0054 b
 where b.tenant_id = p.tenant_id and p.currency <> b.code;

insert into currency_price_archive (tenant_id, kind, item_id, currency, action, years, price)
select p.tenant_id, 'tld', p.tld_id, p.currency, p.action, p.years, p.price
  from tld_pricing p
  join fx_base_0054 b on b.tenant_id = p.tenant_id
 where p.currency <> b.code;
delete from tld_pricing p
 using fx_base_0054 b
 where b.tenant_id = p.tenant_id and p.currency <> b.code;

-- ---------------------------------------------------------------------------
-- invoices: base amounts and the rate lock
-- ---------------------------------------------------------------------------

alter table invoices
    -- Base currency of the company when the invoice was created.
    add column base_currency  text check (base_currency ~ '^[A-Z]{3}$'),
    -- Factor base → `currency` the amounts were computed with
    -- (rate × (1 + margin / 100); 1 for an invoice in the base currency).
    add column fx_rate        numeric(20, 10) check (fx_rate > 0),
    -- From then on the amounts never follow the rate again (payment,
    -- e-invoice). Null on an open invoice: lines with a base amount follow
    -- the current rate.
    add column fx_locked_at   timestamptz;

-- Unit price in the base currency; null for lines typed in the invoice
-- currency (fixed).
alter table invoice_items add column base_unit_price numeric(20, 6);

alter table payment_attempts add column fx_rate numeric(20, 10) check (fx_rate > 0);

-- ---------------------------------------------------------------------------
-- recurring prices in the base currency
-- ---------------------------------------------------------------------------

alter table services
    add column base_recurring_amount       numeric(20, 6) check (base_recurring_amount >= 0),
    add column base_list_recurring_amount  numeric(20, 6) check (base_list_recurring_amount >= 0);
alter table service_addons
    add column base_recurring_amount       numeric(20, 6) check (base_recurring_amount >= 0);
alter table domains
    add column base_recurring_amount       numeric(20, 6) check (base_recurring_amount >= 0);
alter table service_upgrades
    add column base_new_recurring_amount   numeric(20, 6) check (base_new_recurring_amount >= 0);

drop table fx_base_0054;
