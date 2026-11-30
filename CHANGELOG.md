# Changelog

All notable changes to HostingOS are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Every release section becomes the release notes and the `notes_md` of the
signed update manifest (see [docs/RELEASING.md](docs/RELEASING.md)). A
`### Security` heading marks a security release. An optional comment line
sets update metadata, for example:

    <!-- release: rollback_safe=true min_upgradable_from=0.2.0 -->

## [Unreleased]

Nothing has been released yet. The first release will contain the
following.

### Added

- Hosting automation for one hosting company in a single binary
  (`hostingos`) on PostgreSQL: storefront, client area and admin panel on
  the company's own address. `hostingos setup` creates the company and its
  owner. The owner's server pages (`/admin/server`: version, health,
  updates, maintenance mode) need the new `system.manage` permission, which
  only the owner role has. An advanced multi-company mode
  (`HOS_MODE=multi`) runs several companies with an operator console.
- Storefront: products, configurable options, domain search (registrar or
  RDAP), knowledge base, blog and announcements in Turkish and English. SEO
  features: canonical URLs, hreflang, JSON-LD, sitemap, `llms.txt`,
  IndexNow and Markdown twins of pages.
- Cart and checkout: coupons, tax, credit balance. An order leads to an
  invoice, then payment, then automatic provisioning.
- Client area: services (SSO, upgrades, cancellation), VPS/cloud management
  (power, reinstall, snapshots, console, metrics), domains (renewal, name
  servers, lock, privacy, EPP, contacts, DNS), invoices, credit, payment
  methods, support tickets and account security.
- Admin panel: clients, orders, invoices, services, domains, catalogue,
  integrations, e-mail templates, quotes, affiliates, settings, role-based
  access control, audit log, impersonation and global search.
- Billing automation: invoice generation, reminders, suspension and
  termination, domain synchronisation. A PostgreSQL job queue and a cron
  scheduler run in-process or as a separate `hostingos worker`.
- Integrations: Stripe, iyzico, PayTR, PayPal and bank transfer; cPanel/WHM,
  Plesk, DirectAdmin and CyberPanel; Proxmox VE, VMware, Virtualizor and
  Hetzner Cloud; ResellerClub, Namecheap and OpenProvider; SMTP, Resend,
  Postmark and Mailgun; Turkish e-invoice / e-archive integrators. Each
  category has a `mock` provider for development.
- WHMCS import, invoice PDFs and theming.
- REST API (`/api/v1`) with an OpenAPI 3.1 description, API keys,
  idempotency keys, rate-limit headers, and incoming and outgoing webhooks.
- Security: argon2id passwords, CSRF protection, TOTP two-factor
  authentication, OAuth (Google, GitHub), rate limits, credentials
  encrypted at rest and every query scoped to the company.
- Self-update (docs/UPDATES.md):
  - signed release manifests from GitHub Releases or a manifest URL,
    verified with minisign (Ed25519);
  - key rotation, and protection against downgrades and replays;
  - daily jittered checks with in-app and e-mail notifications;
  - one-click install for bare-binary installs, with backup, maintenance
    mode, migrations, health check and automatic rollback;
  - image instructions and an optional deploy webhook for container
    installs;
  - `hostingos update check|status|apply|rollback` and
    `hostingos version --json`.
- Release pipeline: CI (format, lints, tests against PostgreSQL, dependency
  audit). Tag builds produce:
  - static Linux binaries for x86_64 and aarch64;
  - an SBOM, checksums and minisign signatures;
  - a multi-arch container image with provenance;
  - a GitHub Release carrying the signed update manifest.
- Prebuilt container image from `main`: CI publishes
  `ghcr.io/sunucu-com-tr/hostingos:edge` and `:sha-<commit>` after all
  tests and the end-to-end demo test pass (not signed releases).
  `docker-compose.quickstart.yml` runs it with PostgreSQL on
  `http://localhost:8080` for a trial without building, optionally in demo
  mode; `docker-compose.yml` now runs the published image and never builds,
  `docker-compose.build.yml` builds from a checkout instead.
- Deployment: Dockerfile, Docker Compose with Caddy and automatic TLS, a
  systemd unit and an install script that verifies signatures.
  `hostingos healthcheck` is the container health check (no curl or shell
  needed). `HOS_CLIENT_IP_HEADER` reads the visitor address from a CDN
  header such as `CF-Connecting-IP`.
- Public demo mode (`HOS_DEMO_MODE`, docs/DEMO.md): published logins, mock
  integrations only, no outbound connections, a banner with a countdown,
  and a full reset every 30 minutes (configurable, or `hostingos
  demo-reset`). `docker-compose.demo.yml` and runbooks for Coolify.
- Migrations at startup: `hostingos serve --migrate` or
  `HOS_MIGRATE_ON_START=1` applies pending migrations before the port opens
  (always in demo mode), under the same PostgreSQL lock as `hostingos
  migrate`, so both can run at once. While the database is behind the
  running version, pages answer `503` with the maintenance page and
  `/readyz` reports `"schema":"behind"`; once the migrations are in, the
  server serves again without a restart.
- HTTP timeouts for slow clients: `HOS_HTTP_HEADER_TIMEOUT_SECS` (120),
  `HOS_HTTP_BODY_TIMEOUT_SECS` (60, answers `408`) and
  `HOS_HTTP_REQUEST_TIMEOUT_SECS` (120, answers `503`).
- Licensed under the GNU Affero General Public License v3.0 only.
- Storefront template "Atlas" (seventh template) for companies that sell
  servers by specification: a deep brand-tinted hero on an engineering grid
  with a rack drawing of the product groups, a utility bar with phone and
  service status, spec-sheet plans with tabular figures, ruler section
  heads and a deep footer. Pure CSS, no images or scripts; light and dark.
- Storefront SEO and AI-search readiness:
  - Admin → SEO → Meta also overrides the title and description of `/kb`,
    `/blog`, `/announcements`, `/domains`, `/whois`, `/status`, `/contact`
    and of each knowledge-base category, in both languages.
  - Knowledge-base categories have a Markdown introduction (Turkish and
    English) shown on the category page; the short description stays the
    meta description.
  - `/whois` has editable copy like `/status` and `/contact`: the CMS page
    with the `whois` slug (title, lead, sections, FAQ). Migration 0053 adds
    a default Turkish and English page to companies that have no `whois`
    page yet and adds the category introduction column.
  - Knowledge-base articles render content blocks (`:::faq`, `:::steps` …).
    A FAQ block adds FAQPage markup on articles, `/status` and `/whois`.
  - List and route pages carry a WebPage / CollectionPage / ContactPage
    node with `dateModified` when the page has a real date to report.
  - The site audit checks up to 150 pages, sampled across page types and
    languages, and shows how many of the sitemap's pages it covered.
- One main currency, every other currency follows the exchange rate
  (migration 0054):
  - Every price (products, setup fees, add-ons, configurable option values,
    TLDs, fixed coupons, service price overrides) is entered in the main
    currency only, the default one under Billing → Currencies. Other
    currencies show `main price × rate × (1 + margin %)`, rounded to the
    currency: storefront, cart, checkout, client area and API. Admin price
    forms show the main currency only.
  - Each other currency takes the forex selling rate of the Central Bank of
    the Republic of Türkiye (TCMB, cross rates through TRY; the new
    `exchange_rates` task checks at 09:05 and 16:05, and "Update rates now"
    on the currencies page) or a manual rate, plus a margin (0–100 %). The
    page shows the source, the last change and check, and the last failure;
    a failed check keeps the last rate.
  - Unpaid invoices of clients in another currency keep their lines in the
    main currency and follow the rate; a payment (also partial, manual or
    from credit) or an e-invoice fixes the rate for good. The client's
    invoice pages and starting a payment refresh a rate older than 15
    minutes (3-second limit, the last rate otherwise); a gateway payment
    settles at the amount it was started with. Renewal prices of services,
    add-ons and domains are kept in the main currency.
  - The revenue report shows each currency's net in the main currency too,
    every payment at its invoice's fixed rate.
  - `hostingos currency set-base CODE [--apply]` and "Make main currency"
    change the main currency of a company without financial records: prices
    entered earlier in CODE are used, the others converted, every rate
    rebased.
  - Upgrading: prices in the main currency stay; prices in other currencies
    move to an archive that `currency set-base` reads; currencies TCMB
    publishes become automatic; invoices, payments and services are left as
    they are (open invoices in another currency keep their amounts). See
    docs/INSTALL.md, "Upgrading".
- Order configurator (`/cart/configure/{slug}`), one page in numbered steps
  with a live order summary, in every storefront template, light and dark:
  - Plan: the other orderable plans of the group as cards (key features
    from the product's feature list, price for the chosen period); switching
    keeps the period and the choices the other plan also offers.
  - Billing period: cards with the total, the monthly equivalent and how
    much the period saves against paying monthly (only when it is cheaper).
  - Options: values as tiles (a list for long ones) with their price
    difference in the visitor's currency for the chosen period ("Included",
    "+X"); yes/no options and add-ons as switches; quantities as a stepper
    with a slider when there is a maximum, and the unit price.
  - Summary: the plan, each option, add-ons, domains and setup fees, due
    today against renewals (with the monthly equivalent), tax as the store
    shows prices, the currency. On phones a bar with the total and the
    button at the bottom opens the full summary.
  - Works without JavaScript (a plain form post) and with the keyboard;
    prices only come from the server (htmx re-quotes); reduced motion is
    respected; nothing moves when a price changes.
  - Cart, checkout and confirmation share the step indicator
    (configure → cart → account & billing → payment) and the summary; cart
    lines list the chosen options.
  - Group pages: an "Order" button per billing period leads to the
    configurator with that period chosen.
  - Admin (migration 0056): an option's help text, icon, unit, quantity
    bounds and order, and a value's help text (Catalog → Option groups),
    also in English through the translations.

### Fixed

- Recording a payment: a receipt reference already used by a payment of
  another invoice is refused with that invoice's number and nothing is
  recorded (the payment was dropped while the page said "Payment recorded");
  the same entry submitted again on its own invoice says it is already
  recorded (API: `"duplicate": true`; another invoice's reference: `409`).
  Gateway transaction ids stay idempotent as before.
- Plan changes keep the configurable options the new plan offers (same
  option and value, at its option price) in the preview, the upgrade
  invoice, the proration and the new renewal price; options it does not
  offer are listed in the preview and removed with the change (with their
  provisioning values). The new plan used to be priced without them.
- Renewal prices in another currency convert the product and each
  configurable option on their own, like the first charge (checkout
  summary, the service's renewal price, renewal invoices, rate changes and
  staff price edits): at the same rate the renewal equals the first charge
  (it could be 0.01 off).
- Turkish amounts in bank-transfer instructions, e-mails and staff
  notifications are written like on the pages (`4.075,91 ₺`, not
  `₺4.075,91`); English is unchanged.
- Account currency: a signed-in client's cart, checkout and API orders are
  always in the account currency (the header switch no longer changes the
  cart; a cart or API order in another currency is refused). A guest's
  shop currency becomes the account currency at sign-up (form and social
  sign-in).
- Product page: a "Package changes" section sets which products of the
  same type a service may change to (upgrade / downgrade).
- Add funds: the limits (base-currency settings) are shown and checked in
  the client's currency, with a translated message.
- Bank transfer: one open attempt per invoice and gateway, reused when the
  details are shown again, with one code (`HOS…`), the amount formatted as
  money, the code on the admin invoice page and found by the admin search.
  The attempt pins no rate: the amount staff record fixes it and closes the
  attempt (migration 0055 closes or merges existing open ones).
- Combined (mass) payments: the invoices they pay are repriced once when the
  combined invoice is made and then held at its rate; the client area links
  them to the combined invoice instead of offering their own payment.
- Currency conversion: a product with configurable options converts each
  part on its own, so the invoice equals the sum of the lines shown (it was
  0.01 off); invoice lines keep the parts (`base_unit_parts`) so a later
  repricing reproduces them.
- Reports: revenue by product (and by group) no longer counts credit lines
  (top-ups, combined-payment lines) and attributes a line to the product it
  was sold under (an upgrade invoice to the new plan); best sellers describe
  what they count; reports open in the base currency.
- Turkish pages and staff notifications no longer show English text (late
  fee, upgrade period, renewal and manual-setup reasons, payment method
  names, admin search, settings activity, bank-transfer settings errors with
  the line number). Staff notifications follow each staff member's language.
- Renewal lines no longer repeat their period in the description.
- Plan change preview shows the tax and the total due.
- Checkout review shows the credit that will be used and what is left to pay.
- Paid services of products set to manual setup go to the manual setup
  queue (and its counter) instead of staying pending.
- Without a mail service: e-mails are logged as "not delivered" (status
  `undelivered`, earlier log-only rows included), sign-up and verification
  pages no longer promise an e-mail, the admin dashboard warns, and staff can
  mark a client login's e-mail verified (audited).
- Late fees are taxed like the invoice's other taxable lines
  (`billing.late_fee_taxable`, default on).

- CMS pages: the copy pages of `/contact` and `/domains` can be saved again
  (and re-created after deletion), and a page may use a product group's
  slug, which makes it that group's landing page, as documented. Area
  routes (`admin`, `cart`, `checkout` …) stay reserved.
- Product groups can no longer be created or renamed with the slug of a
  route or route copy page (`contact`, `domains`, `whois`, `blog` …); the
  form names the route that already uses it.
- Empty storefront sections no longer advertise themselves: a blog or
  announcements section without a published post in a language, and the
  domain pages while no active TLD has a price, are `noindex`, left out of
  the sitemap and `llms.txt` and not linked from menus, footers, utility
  bars or the home hero (domain search). They return as soon as there is
  content or a priced TLD.
- The opening paragraph of pages, articles and posts is the first real
  paragraph: the date line under the heading is no longer read as the lead,
  and text of neighbouring blocks no longer runs together ("2026Markdown").
- The empty-state heading follows the page heading (`h2`, not `h3`).
- Route pages have longer default descriptions (120–160 characters).
- GEO audit results: Turkish definitions ("… bir hizmettir", "… içindir",
  "… değildir") and English ones ("X is a/an/the …") are recognised,
  sentences split before lower-case words and at the end of blocks, "7 gün
  24 saat" and "2006 yılında" count as concrete data while a lone "x" does
  not, and the FAQ check needs an actual FAQ section (question headings
  alone only count as question headings).

### Security

- The version is no longer exposed on the anonymous `/healthz` and
  `/api/v1/ping` endpoints. It is shown to the owner only.
- `HOS_TRUSTED_PROXIES` (addresses or CIDR ranges): the client address
  headers (`HOS_CLIENT_IP_HEADER`, `X-Forwarded-For`) and
  `X-Forwarded-Proto` count only on connections from these peers, so a
  visitor who reaches the port directly cannot choose their rate-limit
  address. Without it the headers are believed from every peer as before,
  and a warning is logged at startup.
- Public demo: a visitor who sends a request body slowly can no longer
  hold up the demo reset; the body is read in full before the request
  counts as running, and the reset waits at most 30 seconds for running
  requests.

[Unreleased]: https://github.com/sunucu-com-tr/hostingos/commits/main
