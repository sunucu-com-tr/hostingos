-- 0056: how configurable options look on the order page.
--
-- * `config_options.description`: a short help text shown under the option
--   name on the configurator (`/cart/configure/{slug}`), e.g. "Your server's
--   operating system; you can reinstall it later from the client area".
-- * `config_options.icon`: the name of an icon of the storefront icon set
--   (`static/img/icons.svg`, e.g. `cpu`, `hard-drive`, `globe`) shown next to
--   the option; `null` lets the storefront choose one from the option's
--   module key and name.
-- * `config_option_values.description`: a short line under a value's label
--   on its tile, e.g. "Long-term support until 2029".
--
-- The base columns hold the default language; other languages go to
-- `translations.<locale>.description` like the other fields of these rows.
-- Existing rows keep `null` (nothing shown). Additive only: an older binary
-- keeps working on the migrated schema.

alter table config_options
    add column description text,
    add column icon text;

alter table config_option_values
    add column description text;
