//! Product configuration before it goes into the cart
//! (`/cart/configure/{slug}`): one page of numbered steps — plan (the other
//! plans of the product's group), billing cycle, server details, configurable
//! options, the hosting domain and add-ons — beside an itemised order summary
//! that is re-quoted live through htmx (`GET …/quote` with the form fields).
//!
//! Every amount on the page is rendered here: catalogue prices of every
//! cycle at once (CSS shows the ones of the selected cycle, so changing the
//! cycle moves nothing) and the summary from a real quote. The browser
//! computes no price; the form posts without JavaScript, and the server
//! validates and prices it again.
//!
//! In another currency each part is converted on its own (the plan, each
//! option, each add-on; `hos_billing::pricing::unit_parts`), so the "+X" of an
//! option tile is the amount its summary line and the invoice charge.

use std::collections::HashMap;

use askama::Template;
use axum::extract::{Form, Path, Query, State};
use axum::response::Response;
use hos_billing::pricing::ConfigOptionCharge;
use hos_billing::{Quote, QuoteItem, QuoteRequest};
use hos_core::domain::ProductType;
use hos_core::ids::ProductAddonId;
use hos_core::money::BillingCycle;
use hos_db::enums::{ConfigOptionType, DomainRequirement, LineItemType, PayType};
use hos_db::repo::carts::{self, CartRow, NewCartItem};
use hos_db::repo::catalog::{
    self, CatalogAddon, CatalogProduct, ConfigValueTag, ProductConfigOption, ProductGroupRow,
    ProductRow,
};
use hos_db::repo::domains as domain_repo;
use hos_domains::name::DomainName;
use http::HeaderMap;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;
use serde_json::{Map, Value, json};

use super::{TotalsView, client_of, resolve_cart, totals_view, user_error};
use crate::error::{AppError, AppResult};
use crate::flash::{self, SetFlash};
use crate::forms::FormErrors;
use crate::routes::storefront::localized;
use crate::state::AppState;
use crate::tenant::Tenant;
use crate::view::{PageCtx, render, render_status};

/// Choice options with more values than this are a list, not tiles.
const MAX_TILES: usize = 12;
/// Feature bullets shown on a plan card.
const PLAN_SPECS: usize = 4;

/// The price of something for one billing cycle. The page renders one per
/// cycle the product is sold for; CSS shows those of the checked cycle.
pub struct CyclePrice {
    /// `monthly`, `annual`, …
    pub cycle: String,
    /// What is shown ("+₺450,00 /ay", "Dahil").
    pub text: String,
    /// Small print (setup fee); empty when none.
    pub note: String,
    /// Costs nothing for this cycle.
    pub included: bool,
    /// Cannot be ordered with this cycle.
    pub unavailable: bool,
    /// The amount in the cart currency (zero when included / unavailable).
    pub amount: Decimal,
    /// The cycle selected when the page was rendered (shown by browsers
    /// without `:has()`).
    pub current: bool,
}

/// Another plan of the same group, as a card of the plan step.
pub struct PlanCard {
    /// Product slug.
    pub slug: String,
    /// Localized name.
    pub name: String,
    /// The first feature bullets.
    pub specs: Vec<String>,
    /// Configurator of the plan with the selected cycle.
    pub href: String,
    /// The plan being configured.
    pub current: bool,
    /// Marked "popular".
    pub featured: bool,
    /// Price per cycle of the configured plan (`text` = amount, `note` =
    /// per-month equivalent).
    pub prices: Vec<CyclePrice>,
}

/// A billing cycle card.
pub struct CycleCard {
    /// Form value.
    pub value: String,
    /// "Yıllık".
    pub label: String,
    /// Price of the period.
    pub total: String,
    /// Per-month equivalent of a longer period; empty for monthly / one-off.
    pub per_month: String,
    /// "Kurulum ücreti …"; empty when none.
    pub setup: String,
    /// Whole-percent saving over paying monthly ([`savings_percent`]).
    pub save: Option<u32>,
    /// Selected.
    pub checked: bool,
}

/// A value of a choice option.
pub struct ValueView {
    /// Value id.
    pub id: String,
    /// Localized label.
    pub label: String,
    /// Localized description; empty when none.
    pub description: String,
    /// Letter on the tile (labels that start with a letter); empty: none.
    pub mark: String,
    /// The label is a figure ("8 GB"): shown large, spec-sheet style.
    pub figure: bool,
    /// Price per cycle.
    pub prices: Vec<CyclePrice>,
    /// Selected.
    pub checked: bool,
}

/// A configurable option as shown.
pub struct OptionView {
    /// Option id.
    pub id: String,
    /// Localized name.
    pub name: String,
    /// Localized help text; empty when none.
    pub description: String,
    /// Icon name.
    pub icon: String,
    /// `tiles` | `list` | `toggle` | `qty`.
    pub kind: &'static str,
    /// Values (`toggle` / `qty`: the one value).
    pub values: Vec<ValueView>,
    /// Quantity (`qty`).
    pub qty: i32,
    /// Lower bound (`qty`).
    pub min: i32,
    /// Upper bound (`qty`; 0 = none).
    pub max: i32,
    /// Unit label (`qty`).
    pub unit: String,
}

impl OptionView {
    /// Whether the (only) value of a toggle is selected.
    pub fn on(&self) -> bool {
        self.values.first().is_some_and(|v| v.checked)
    }
}

/// An addon as shown.
pub struct AddonView {
    /// Addon id.
    pub id: String,
    /// Icon (from its name, like an option's).
    pub icon: String,
    /// Name.
    pub name: String,
    /// Description.
    pub description: String,
    /// Price per cycle.
    pub prices: Vec<CyclePrice>,
    /// Ticked.
    pub checked: bool,
}

/// One row of the order summary.
pub struct SumLine {
    /// "VPS 4", "İşletim Sistemi", "Kurulum ücreti".
    pub label: String,
    /// Small print next to the label (cycle, chosen value, quantity).
    pub detail: String,
    /// Formatted amount; empty when it is part of the row above.
    pub amount: String,
    /// Costs nothing (shown as "included").
    pub included: bool,
    /// Indented under the plan.
    pub sub: bool,
    /// `plan` | `option` | `addon` | `domain` | `setup` | `discount`.
    pub kind: &'static str,
}

/// Live summary (fragment).
pub struct SummaryView {
    /// Rows; they add up to the subtotal.
    pub lines: Vec<SumLine>,
    /// Totals.
    pub totals: Option<TotalsView>,
    /// Why it cannot be priced.
    pub error: String,
}

impl SummaryView {
    fn failed(error: String) -> Self {
        Self {
            lines: Vec::new(),
            totals: None,
            error,
        }
    }
}

/// Parsed configuration form.
#[derive(Debug, Default, Clone)]
pub struct ConfigInput {
    /// Billing cycle.
    pub cycle: Option<BillingCycle>,
    /// `config_selections` JSON.
    pub selections: Map<String, Value>,
    /// Ticked addons.
    pub addons: Vec<ProductAddonId>,
    /// `none` | `register` | `transfer` | `existing`.
    pub domain_mode: String,
    /// Domain as typed.
    pub domain: String,
    /// Transfer code.
    pub epp: String,
    /// Server hostname.
    pub hostname: String,
    /// SSH public key.
    pub ssh_key: String,
}

struct Loaded {
    product: ProductRow,
    /// Enabled cycles: `(cycle, price, setup fee)` in the cart currency.
    cycles: Vec<(BillingCycle, Decimal, Decimal)>,
    /// Enabled cycles in the base currency (savings are computed on them,
    /// so they do not depend on the visitor's currency).
    base_cycles: Vec<(BillingCycle, Decimal)>,
    options: Vec<ProductConfigOption>,
    addons: Vec<CatalogAddon>,
    /// The product's group and its orderable, priced products (cart
    /// currency); `None` without a group.
    group: Option<(ProductGroupRow, Vec<CatalogProduct>)>,
}

impl Loaded {
    fn is_server(&self) -> bool {
        matches!(
            self.product.product_type,
            ProductType::Vps | ProductType::Cloud | ProductType::Dedicated
        )
    }
}

async fn load(state: &AppState, tenant: &Tenant, cart: &CartRow, slug: &str) -> AppResult<Loaded> {
    let product = catalog::product_by_slug(&state.pool, tenant.id, slug)
        .await?
        .filter(|p| !p.is_retired)
        .ok_or(AppError::NotFound)?;
    let cycles = catalog::product_pricing_in(&state.pool, tenant.id, product.id, cart.currency)
        .await?
        .into_iter()
        .filter(|p| p.is_enabled)
        .map(|p| (p.billing_cycle, p.price, p.setup_fee))
        .collect();
    let base_cycles = catalog::product_pricing(&state.pool, tenant.id, product.id)
        .await?
        .into_iter()
        .filter(|p| p.is_enabled)
        .map(|p| (p.billing_cycle, p.price))
        .collect();
    // Values without a base-currency price for a cycle another value has
    // are not offered (pricing would refuse them; they are never free).
    let options = catalog::product_config_options(
        &mut *state.pool.acquire().await?,
        tenant.id,
        product.id,
        cart.currency,
    )
    .await?
    .into_iter()
    .map(|mut o| {
        o.values.retain(catalog::ConfigValueTag::offered);
        o
    })
    .filter(|o| !o.option.is_hidden && !o.values.is_empty())
    .collect();
    let addons = catalog::addons_for_product(
        &mut *state.pool.acquire().await?,
        tenant.id,
        product.id,
        cart.currency,
    )
    .await?
    .into_iter()
    .filter(|a| a.addon.show_on_order && !a.addon.is_hidden)
    .collect();
    let group = match product.group_id {
        Some(gid) => catalog::catalog(&state.pool, tenant.id, cart.currency, false)
            .await?
            .into_iter()
            .find(|g| g.group.id == gid)
            .map(|g| {
                let products = g
                    .products
                    .into_iter()
                    .filter(|p| {
                        p.product.id == product.id
                            || (p.product.is_orderable() && !p.prices.is_empty())
                    })
                    .collect();
                (g.group, products)
            }),
        None => None,
    };
    Ok(Loaded {
        product,
        cycles,
        base_cycles,
        options,
        addons,
        group,
    })
}

fn field<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    pairs
        .iter()
        .rev()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// Reads the form (or query) fields; defaults come from the catalog.
fn parse(l: &Loaded, pairs: &[(String, String)], defaults: bool) -> ConfigInput {
    let mut input = ConfigInput {
        cycle: field(pairs, "cycle")
            .and_then(|c| c.parse().ok())
            .filter(|c| l.cycles.iter().any(|(cc, _, _)| cc == c))
            .or_else(|| l.cycles.first().map(|c| c.0)),
        domain_mode: field(pairs, "domain_mode").unwrap_or("").to_owned(),
        domain: field(pairs, "domain").unwrap_or("").trim().to_owned(),
        epp: field(pairs, "epp").unwrap_or("").trim().to_owned(),
        hostname: field(pairs, "hostname")
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase(),
        ssh_key: field(pairs, "ssh_key").unwrap_or("").trim().to_owned(),
        ..ConfigInput::default()
    };
    if input.domain_mode.is_empty() {
        input.domain_mode = match l.product.requires_domain {
            DomainRequirement::None => "none",
            DomainRequirement::Optional => {
                if input.domain.is_empty() {
                    "none"
                } else {
                    "register"
                }
            }
            DomainRequirement::Required => "register",
        }
        .to_owned();
    }
    for o in &l.options {
        let id = o.option.id.to_string();
        let first = o.values[0].id.to_string();
        match o.option.option_type {
            ConfigOptionType::Dropdown | ConfigOptionType::Radio => {
                let v = field(pairs, &format!("opt_{id}"))
                    .filter(|v| o.values.iter().any(|x| x.id.to_string() == *v))
                    .map(str::to_owned)
                    .unwrap_or(first);
                input.selections.insert(id, json!({ "value_id": v }));
            }
            ConfigOptionType::YesNo => {
                if field(pairs, &format!("opt_{id}")).is_some_and(|v| v == first) {
                    input.selections.insert(id, json!({ "value_id": first }));
                }
            }
            ConfigOptionType::Quantity => {
                let mut q = field(pairs, &format!("qty_{id}"))
                    .and_then(|v| v.trim().parse::<i32>().ok())
                    .unwrap_or(o.option.min_quantity);
                // A link (plan switch) opens within this plan's bounds; a
                // posted quantity out of them is refused by the quote.
                if defaults {
                    let (min, max) = (o.option.min_quantity, o.option.max_quantity);
                    q = q.max(min);
                    if max > 0 {
                        q = q.min(max);
                    }
                }
                if q > 0 || o.option.min_quantity > 0 {
                    input
                        .selections
                        .insert(id, json!({ "value_id": first, "quantity": q }));
                }
            }
        }
    }
    for a in &l.addons {
        let key = format!("addon_{}", a.addon.id);
        if field(pairs, &key).is_some() && !defaults {
            input.addons.push(a.addon.id);
        }
    }
    input
}

/// Whether `h` is a plausible server hostname (`vps1.example.com`).
pub fn valid_hostname(h: &str) -> bool {
    h.len() <= 253
        && h.contains('.')
        && h.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
}

/// Whether `k` looks like one OpenSSH public key line.
pub fn valid_ssh_key(k: &str) -> bool {
    let mut parts = k.split_whitespace();
    let kind = parts.next().unwrap_or("");
    let body = parts.next().unwrap_or("");
    k.len() <= 8192
        && !k.contains('\n')
        && [
            "ssh-ed25519",
            "ssh-rsa",
            "ecdsa-sha2-nistp256",
            "ecdsa-sha2-nistp384",
            "ecdsa-sha2-nistp521",
            "sk-ssh-ed25519@openssh.com",
            "sk-ecdsa-sha2-nistp256@openssh.com",
        ]
        .contains(&kind)
        && body.len() >= 32
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
}

/// Whole-percent saving of paying `price` for a `months`-month period over
/// paying `monthly` every month, rounded down; `None` unless it is cheaper
/// by at least 1 % (and for monthly or one-off periods).
pub fn savings_percent(monthly: Decimal, price: Decimal, months: u32) -> Option<u32> {
    if months <= 1 || monthly <= Decimal::ZERO || price < Decimal::ZERO {
        return None;
    }
    let full = monthly * Decimal::from(months);
    if price >= full {
        return None;
    }
    ((full - price) * Decimal::ONE_HUNDRED / full)
        .floor()
        .to_u32()
        .filter(|p| *p >= 1)
}

/// Icon of a configurable option: the one set by staff (a name of the icon
/// set), else one matching its module key or name, else a neutral one.
pub fn option_icon(module_key: Option<&str>, name: &str, icon: Option<&str>) -> String {
    if let Some(i) = icon.map(str::trim).filter(|i| {
        !i.is_empty()
            && i.len() <= 40
            && i.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    }) {
        return i.to_owned();
    }
    let text = format!("{} {}", module_key.unwrap_or_default(), name)
        .to_lowercase()
        .replace('\u{307}', "");
    let words: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let any = |list: &[&str]| words.iter().any(|w| list.contains(w));
    let icon = if any(&[
        "os", "template", "image", "distro", "işletim", "system", "sistem",
    ]) {
        "terminal"
    } else if any(&[
        "location",
        "region",
        "datacenter",
        "datacentre",
        "dc",
        "zone",
        "konum",
        "lokasyon",
        "merkezi",
        "bölge",
    ]) {
        "map-pin"
    } else if any(&["cpu", "core", "cores", "vcpu", "işlemci", "çekirdek"]) {
        "cpu"
    } else if any(&["ram", "memory", "bellek"]) {
        "layers"
    } else if any(&[
        "disk", "storage", "ssd", "nvme", "hdd", "depolama", "alan", "alanı",
    ]) {
        "hard-drive"
    } else if any(&["ip", "ipv4", "ipv6", "ips", "adres", "adresi"]) {
        "globe"
    } else if any(&["backup", "backups", "yedek", "yedekleme", "snapshot"]) {
        "history"
    } else if any(&["bandwidth", "traffic", "trafik", "port", "network", "ağ"]) {
        "activity"
    } else if any(&["ddos", "firewall", "security", "güvenlik", "koruma"]) {
        "shield"
    } else if any(&["ssl", "certificate", "sertifika"]) {
        "lock"
    } else if any(&["license", "licence", "lisans", "cpanel", "plesk", "panel"]) {
        "key"
    } else if any(&[
        "managed",
        "yönetilen",
        "yönetimli",
        "support",
        "destek",
        "hizmet",
    ]) {
        "life-buoy"
    } else {
        "sliders"
    };
    icon.to_owned()
}

/// The letter of a value tile and whether the label is a figure: "Ubuntu
/// 24.04" → `("U", false)`, "8 GB" → `("", true)`.
fn tile_mark(label: &str, turkish: bool) -> (String, bool) {
    match label.trim().chars().next() {
        Some(c) if c.is_ascii_digit() => (String::new(), true),
        Some('i') if turkish => ("İ".into(), false),
        Some(c) if c.is_alphabetic() => (c.to_uppercase().collect(), false),
        _ => (String::new(), false),
    }
}

/// Localized names of a product's options and values, for summary rows and
/// cart lines (the quote carries the names in the default language).
pub struct OptionNames {
    options: HashMap<String, (String, ConfigOptionType, String)>,
    values: HashMap<String, String>,
    /// Option id → its place on the configurator (sort order).
    order: HashMap<String, usize>,
}

impl OptionNames {
    /// From the product's options.
    pub fn new(ctx: &PageCtx, options: &[ProductConfigOption]) -> Self {
        let (locale, default) = (ctx.locale, ctx.default_locale);
        let mut names = Self {
            options: HashMap::new(),
            values: HashMap::new(),
            order: HashMap::new(),
        };
        for (i, o) in options.iter().enumerate() {
            names.order.insert(o.option.id.to_string(), i);
            names.options.insert(
                o.option.id.to_string(),
                (
                    localized(
                        &o.option.name,
                        &o.option.translations,
                        locale,
                        default,
                        "name",
                    ),
                    o.option.option_type,
                    localized(
                        o.option.unit.as_deref().unwrap_or_default(),
                        &o.option.translations,
                        locale,
                        default,
                        "unit",
                    ),
                ),
            );
            for v in &o.values {
                names.values.insert(
                    v.id.to_string(),
                    localized(&v.label, &v.translations, locale, default, "label"),
                );
            }
        }
        names
    }

    /// The charges in the order the configurator shows their options.
    pub fn in_order<'a>(&self, charges: &'a [ConfigOptionCharge]) -> Vec<&'a ConfigOptionCharge> {
        let mut out: Vec<&ConfigOptionCharge> = charges.iter().collect();
        out.sort_by_key(|c| {
            self.order
                .get(&c.option_id.to_string())
                .copied()
                .unwrap_or(usize::MAX)
        });
        out
    }

    /// `(name, chosen value)` of a charge: `("RAM", "8 GB")`; a yes/no option
    /// `("Yedekleme", "")`; a quantity `("Ek IPv4", "3 IP")`.
    pub fn describe(&self, c: &ConfigOptionCharge) -> (String, String) {
        let (name, kind, unit) = self
            .options
            .get(&c.option_id.to_string())
            .cloned()
            .unwrap_or_else(|| {
                (
                    c.option_name.clone(),
                    ConfigOptionType::Dropdown,
                    String::new(),
                )
            });
        let label = self
            .values
            .get(&c.value_id.to_string())
            .cloned()
            .unwrap_or_else(|| c.value_label.clone());
        let detail = match kind {
            ConfigOptionType::YesNo => String::new(),
            ConfigOptionType::Quantity if unit.is_empty() => format!("× {}", c.quantity),
            ConfigOptionType::Quantity => format!("{} {unit}", c.quantity),
            _ if c.quantity > 1 => format!("{} × {label}", c.quantity),
            _ => label,
        };
        (name, detail)
    }
}

/// What goes into the cart / the quote.
struct Planned {
    items: Vec<QuoteItem>,
    hosting_domain: Option<String>,
    domain_child: Option<(LineItemType, String, i16)>,
}

/// Validates the configuration (field errors) and plans the items.
async fn plan(
    state: &AppState,
    tenant: &Tenant,
    ctx: &PageCtx,
    l: &Loaded,
    input: &ConfigInput,
    errors: &mut FormErrors,
) -> AppResult<Option<Planned>> {
    let Some(cycle) = input.cycle else {
        errors.add_general(ctx.t("cart.errors.not_available"));
        return Ok(None);
    };
    let mut product = QuoteItem::product(l.product.id, cycle);
    product.config_selections = Value::Object(input.selections.clone());
    let mut items = vec![product];
    for a in &input.addons {
        items.push(QuoteItem {
            parent: Some(0),
            item_type: LineItemType::Addon,
            product_id: None,
            addon_id: Some(*a),
            domain_name: None,
            billing_cycle: None,
            years: None,
            quantity: 1,
            config_selections: json!({}),
        });
    }
    let mut hosting_domain = None;
    let mut domain_child = None;
    let mode = input.domain_mode.as_str();
    let allowed = match l.product.requires_domain {
        DomainRequirement::None => ["none"].as_slice(),
        DomainRequirement::Optional => ["none", "register", "transfer", "existing"].as_slice(),
        DomainRequirement::Required => ["register", "transfer", "existing"].as_slice(),
    };
    if !allowed.contains(&mode) {
        errors.add("domain", ctx.t("cart.errors.domain_required"));
    } else if mode != "none" {
        match DomainName::from_user_input(&input.domain) {
            Err(_) => errors.add("domain", ctx.t("cart.errors.domain_invalid")),
            Ok(name) => {
                let ascii = name.as_str().to_owned();
                if mode == "register" || mode == "transfer" {
                    match domain_repo::match_tld(&state.pool, tenant.id, &ascii)
                        .await?
                        .filter(|t| t.is_active)
                    {
                        None => errors.add(
                            "domain",
                            ctx.tv("cart.errors.tld_unsupported", "domain", name.to_unicode()),
                        ),
                        Some(tld) => {
                            if mode == "transfer" && tld.requires_epp && input.epp.is_empty() {
                                errors.add(
                                    "epp",
                                    ctx.tv("cart.errors.epp_required", "domain", name.to_unicode()),
                                );
                            }
                            let (kind, years) = if mode == "transfer" {
                                (LineItemType::DomainTransfer, 1)
                            } else {
                                (LineItemType::DomainRegister, tld.min_years.max(1))
                            };
                            let mut d = QuoteItem::domain(kind, &ascii, years);
                            d.parent = Some(0);
                            items.push(d);
                            domain_child = Some((kind, ascii.clone(), years));
                        }
                    }
                }
                hosting_domain = Some(ascii);
            }
        }
    }
    if input.epp.len() > 128 {
        errors.add("epp", ctx.t("cart.errors.epp_invalid"));
    }
    if l.is_server() {
        if !valid_hostname(&input.hostname) {
            errors.add("hostname", ctx.t("cart.errors.hostname"));
        }
        if !input.ssh_key.is_empty() && !valid_ssh_key(&input.ssh_key) {
            errors.add("ssh_key", ctx.t("cart.errors.ssh_key"));
        }
    }
    items[0].domain_name = hosting_domain.clone();
    Ok(Some(Planned {
        items,
        hosting_domain,
        domain_child,
    }))
}

/// The itemised summary of a quote of this page's items: the plan's own
/// price, each option, add-ons and domains, then setup fees and discount —
/// the rows add up to the subtotal. With tax-inclusive catalogue prices a
/// line's net amount cannot be split into its gross option prices, so the
/// options are listed under the plan without amounts.
fn summary_view(ctx: &PageCtx, l: &Loaded, q: &Quote) -> SummaryView {
    let cur = q.currency;
    let money = |d: &Decimal| ctx.money_in(d, &cur);
    let (locale, default) = (ctx.locale, ctx.default_locale);
    let names = OptionNames::new(ctx, &l.options);
    let product_name = localized(
        &l.product.name,
        &l.product.translations,
        locale,
        default,
        "name",
    );
    let mut lines = Vec::new();
    for line in &q.lines {
        match line.item_type {
            LineItemType::Product => {
                let folded = q.prices_include_tax && line.taxable;
                let qty = Decimal::from(line.quantity);
                let options: Decimal = if folded {
                    Decimal::ZERO
                } else {
                    line.config_options.iter().map(|c| c.amount * qty).sum()
                };
                let own = line.base_amount - options;
                lines.push(SumLine {
                    label: product_name.clone(),
                    detail: line
                        .billing_cycle
                        .map(|c| ctx.cycle(&c))
                        .unwrap_or_default(),
                    amount: money(&own),
                    included: false,
                    sub: false,
                    kind: "plan",
                });
                for c in names.in_order(&line.config_options) {
                    let (label, detail) = names.describe(c);
                    let amount = c.amount * qty;
                    lines.push(SumLine {
                        label,
                        detail,
                        amount: if folded {
                            String::new()
                        } else {
                            money(&amount)
                        },
                        included: !folded && amount.is_zero(),
                        sub: true,
                        kind: "option",
                    });
                }
            }
            LineItemType::Addon => {
                let name = line
                    .addon_id
                    .and_then(|id| l.addons.iter().find(|a| a.addon.id == id))
                    .map_or_else(
                        || line.description.clone(),
                        |a| {
                            localized(
                                &a.addon.name,
                                &a.addon.translations,
                                locale,
                                default,
                                "name",
                            )
                        },
                    );
                lines.push(SumLine {
                    label: name,
                    detail: ctx.t("cart.line.addon"),
                    amount: money(&line.base_amount),
                    included: line.base_amount.is_zero(),
                    sub: false,
                    kind: "addon",
                });
            }
            LineItemType::DomainRegister | LineItemType::DomainTransfer => {
                let name = line
                    .domain_name
                    .as_deref()
                    .map(hos_domains::name::to_unicode)
                    .unwrap_or_default();
                let kind = if line.item_type == LineItemType::DomainTransfer {
                    ctx.t("cart.line.transfer")
                } else {
                    ctx.tn("cart.line.years", i64::from(line.years.unwrap_or(1)))
                };
                lines.push(SumLine {
                    label: name,
                    detail: kind,
                    amount: money(&line.base_amount),
                    included: line.base_amount.is_zero(),
                    sub: false,
                    kind: "domain",
                });
            }
            _ => lines.push(SumLine {
                label: line.description.clone(),
                detail: String::new(),
                amount: money(&line.base_amount),
                included: line.base_amount.is_zero(),
                sub: false,
                kind: "addon",
            }),
        }
    }
    if !q.setup_total.is_zero() {
        lines.push(SumLine {
            label: ctx.t("cart.summary.setup_fee"),
            detail: String::new(),
            amount: money(&q.setup_total),
            included: false,
            sub: false,
            kind: "setup",
        });
    }
    if !q.discount_total.is_zero() {
        lines.push(SumLine {
            label: ctx.t("cart.summary.discount"),
            detail: q
                .coupon
                .as_ref()
                .map(|c| c.code.clone())
                .unwrap_or_default(),
            amount: format!("−{}", money(&q.discount_total)),
            included: false,
            sub: false,
            kind: "discount",
        });
    }
    let mut totals = totals_view(ctx, q);
    totals.itemized = true;
    SummaryView {
        lines,
        totals: Some(totals),
        error: String::new(),
    }
}

async fn summary(
    state: &AppState,
    tenant: &Tenant,
    ctx: &PageCtx,
    cart: &CartRow,
    l: &Loaded,
    items: Vec<QuoteItem>,
) -> AppResult<(SummaryView, Option<Quote>)> {
    let req = QuoteRequest {
        currency: cart.currency,
        items,
        coupon_code: cart.coupon_code.clone(),
        client_id: client_of(ctx, tenant.id).map(|(_, c)| c),
        country_code: None,
        region: None,
    };
    match state.billing.quote(tenant.id, &req).await {
        Ok(q) => Ok((summary_view(ctx, l, &q), Some(q))),
        Err(e) => Ok((SummaryView::failed(user_error(ctx, e)?), None)),
    }
}

#[derive(Template)]
#[template(path = "cart/configure.html")]
struct ConfigurePage {
    ctx: PageCtx,
    slug: String,
    name: String,
    tagline: String,
    group_name: String,
    group_href: String,
    plans: Vec<PlanCard>,
    cycles: Vec<CycleCard>,
    options: Vec<OptionView>,
    addons: Vec<AddonView>,
    /// `(value, label, icon)`.
    domain_modes: Vec<(String, String, &'static str)>,
    is_server: bool,
    input: ConfigInput,
    errors: FormErrors,
    summary: SummaryView,
    /// The fragment is part of the page: no out-of-band copies.
    oob: bool,
}
crate::page!(ConfigurePage);

impl ConfigurePage {
    fn cycle_value(&self) -> &str {
        self.input.cycle.map_or("", |c| c.as_str())
    }

    /// A longer period is cheaper per month: only then the step says so.
    fn has_saving(&self) -> bool {
        self.cycles.iter().any(|c| c.save.is_some())
    }
}

#[derive(Template)]
#[template(path = "cart/_config_summary.html")]
struct SummaryFragment {
    ctx: PageCtx,
    summary: SummaryView,
    oob: bool,
}
crate::page!(SummaryFragment);

/// `+₺450,00 /ay`, or "included" when free.
fn cycle_price(
    ctx: &PageCtx,
    cycle: BillingCycle,
    current: Option<BillingCycle>,
    price: Option<(Decimal, Decimal)>,
    each: bool,
) -> CyclePrice {
    let current = Some(cycle) == current;
    let Some((price, setup)) = price else {
        return CyclePrice {
            cycle: cycle.as_str().to_owned(),
            text: ctx.t("cart.configure.unavailable"),
            note: String::new(),
            included: false,
            unavailable: true,
            amount: Decimal::ZERO,
            current,
        };
    };
    let note = if setup.is_zero() {
        String::new()
    } else {
        ctx.tv("cart.configure.setup_fee", "amount", ctx.money(&setup))
    };
    let (text, included) = if price.is_zero() {
        (ctx.t("cart.configure.included"), true)
    } else if each {
        (
            ctx.tv(
                "cart.configure.unit_price",
                "price",
                format!("{} {}", ctx.money(&price), ctx.per(&cycle)),
            ),
            false,
        )
    } else {
        (format!("+{} {}", ctx.money(&price), ctx.per(&cycle)), false)
    };
    CyclePrice {
        cycle: cycle.as_str().to_owned(),
        text,
        note,
        included,
        unavailable: false,
        amount: price,
        current,
    }
}

/// Price of an option value for a cycle (cart currency): `(price, setup)`;
/// a cycle no currency prices is free.
fn value_price(v: &ConfigValueTag, cycle: BillingCycle) -> Option<(Decimal, Decimal)> {
    match v.price_for(cycle) {
        Ok(Some(t)) => Some((t.price, t.setup_fee)),
        Ok(None) => Some((Decimal::ZERO, Decimal::ZERO)),
        Err(()) => None,
    }
}

fn plan_cards(ctx: &PageCtx, l: &Loaded, cycle: Option<BillingCycle>) -> Vec<PlanCard> {
    let Some((_, products)) = &l.group else {
        return Vec::new();
    };
    if products.len() < 2 || !products.iter().any(|p| p.product.id == l.product.id) {
        return Vec::new();
    }
    let (locale, default) = (ctx.locale, ctx.default_locale);
    let query = cycle.map_or(String::new(), |c| format!("?cycle={}", c.as_str()));
    let mut cards: Vec<PlanCard> = products
        .iter()
        .map(|p| {
            let card =
                crate::routes::storefront::ProductCard::new(p, locale, default, String::new());
            PlanCard {
                href: format!(
                    "{}{query}",
                    ctx.url(format!("/cart/configure/{}", p.product.slug))
                ),
                current: p.product.id == l.product.id,
                featured: p.product.is_featured,
                specs: card.features.into_iter().take(PLAN_SPECS).collect(),
                prices: l
                    .cycles
                    .iter()
                    .map(|(c, _, _)| {
                        let tag = p.prices.iter().find(|t| t.billing_cycle == *c);
                        let current = Some(*c) == cycle;
                        match tag {
                            Some(t) => CyclePrice {
                                cycle: c.as_str().to_owned(),
                                text: ctx.money(&t.price),
                                note: per_month(ctx, *c, t.price),
                                included: false,
                                unavailable: false,
                                amount: t.price,
                                current,
                            },
                            None => CyclePrice {
                                cycle: c.as_str().to_owned(),
                                text: "—".into(),
                                note: ctx.t("cart.configure.plan_no_cycle"),
                                included: false,
                                unavailable: true,
                                amount: Decimal::ZERO,
                                current,
                            },
                        }
                    })
                    .collect(),
                slug: p.product.slug.clone(),
                name: card.name,
            }
        })
        .collect();
    let names: Vec<&str> = cards.iter().map(|c| c.name.as_str()).collect();
    let skip = shared_name_prefix(&names);
    if skip > 0 {
        for card in &mut cards {
            card.name = card
                .name
                .split_whitespace()
                .skip(skip)
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    cards
}

/// Number of leading words every plan name shares ("Object Storage 5 GB",
/// "Object Storage 1 TB" → 2), dropped from the cards of the plan step so
/// the part that differs is what is read. Zero unless at least two words
/// remain in every name: "Cloud Node 1" stays whole.
fn shared_name_prefix(names: &[&str]) -> usize {
    let words: Vec<Vec<&str>> = names
        .iter()
        .map(|n| n.split_whitespace().collect())
        .collect();
    let Some(first) = words.first() else {
        return 0;
    };
    let shared = (0..first.len())
        .take_while(|i| words.iter().all(|w| w.get(*i) == first.get(*i)))
        .count();
    if shared > 0 && words.iter().all(|w| w.len() >= shared + 2) {
        shared
    } else {
        0
    }
}

/// "≈ ₺74,92 aylık" for a period longer than a month; empty otherwise.
fn per_month(ctx: &PageCtx, cycle: BillingCycle, price: Decimal) -> String {
    match cycle.months() {
        Some(m) if m > 1 => ctx.tv(
            "cart.configure.per_month",
            "amount",
            ctx.money(&(price / Decimal::from(m)).round_dp(2)),
        ),
        _ => String::new(),
    }
}

fn cycle_cards(ctx: &PageCtx, l: &Loaded, cycle: Option<BillingCycle>) -> Vec<CycleCard> {
    let base_monthly = l
        .base_cycles
        .iter()
        .find(|(c, _)| *c == BillingCycle::Monthly)
        .map(|(_, p)| *p);
    l.cycles
        .iter()
        .map(|(c, price, setup)| {
            let save = match (base_monthly, l.base_cycles.iter().find(|(bc, _)| bc == c)) {
                (Some(m), Some((_, p))) => c.months().and_then(|n| savings_percent(m, *p, n)),
                _ => None,
            };
            CycleCard {
                value: c.as_str().to_owned(),
                label: ctx.cycle(c),
                total: ctx.money(price),
                per_month: match c {
                    BillingCycle::Monthly => ctx.t("storefront.catalog.billed_monthly"),
                    BillingCycle::OneTime => ctx.t("cart.configure.paid_once"),
                    _ => per_month(ctx, *c, *price),
                },
                setup: if setup.is_zero() {
                    String::new()
                } else {
                    ctx.tv("storefront.catalog.setup_fee", "amount", ctx.money(setup))
                },
                save,
                checked: Some(*c) == cycle,
            }
        })
        .collect()
}

fn option_views(ctx: &PageCtx, l: &Loaded, input: &ConfigInput) -> Vec<OptionView> {
    let (locale, default) = (ctx.locale, ctx.default_locale);
    let turkish = locale.as_str() == "tr";
    let cycles: Vec<BillingCycle> = l.cycles.iter().map(|c| c.0).collect();
    l.options
        .iter()
        .map(|o| {
            let id = o.option.id.to_string();
            let sel = input.selections.get(&id);
            let selected = sel
                .and_then(|s| s.get("value_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let kind = match o.option.option_type {
                ConfigOptionType::Dropdown | ConfigOptionType::Radio
                    if o.values.len() > MAX_TILES =>
                {
                    "list"
                }
                ConfigOptionType::Dropdown | ConfigOptionType::Radio => "tiles",
                ConfigOptionType::YesNo => "toggle",
                ConfigOptionType::Quantity => "qty",
            };
            let name = localized(
                &o.option.name,
                &o.option.translations,
                locale,
                default,
                "name",
            );
            OptionView {
                icon: option_icon(
                    o.option.module_key.as_deref(),
                    &o.option.name,
                    o.option.icon.as_deref(),
                ),
                description: localized(
                    o.option.description.as_deref().unwrap_or_default(),
                    &o.option.translations,
                    locale,
                    default,
                    "description",
                ),
                kind,
                values: o
                    .values
                    .iter()
                    .map(|v| {
                        let label = localized(&v.label, &v.translations, locale, default, "label");
                        let (mark, figure) = tile_mark(&label, turkish);
                        let vid = v.id.to_string();
                        ValueView {
                            checked: vid == selected,
                            description: localized(
                                v.description.as_deref().unwrap_or_default(),
                                &v.translations,
                                locale,
                                default,
                                "description",
                            ),
                            prices: cycles
                                .iter()
                                .map(|c| {
                                    cycle_price(
                                        ctx,
                                        *c,
                                        input.cycle,
                                        value_price(v, *c),
                                        kind == "qty",
                                    )
                                })
                                .collect(),
                            id: vid,
                            mark,
                            figure,
                            label,
                        }
                    })
                    .collect(),
                qty: sel
                    .and_then(|s| s.get("quantity"))
                    .and_then(Value::as_i64)
                    .and_then(|q| i32::try_from(q).ok())
                    .unwrap_or(o.option.min_quantity),
                min: o.option.min_quantity,
                max: o.option.max_quantity,
                unit: localized(
                    o.option.unit.as_deref().unwrap_or_default(),
                    &o.option.translations,
                    locale,
                    default,
                    "unit",
                ),
                name,
                id,
            }
        })
        .collect()
}

fn addon_views(ctx: &PageCtx, l: &Loaded, input: &ConfigInput) -> Vec<AddonView> {
    let (locale, default) = (ctx.locale, ctx.default_locale);
    l.addons
        .iter()
        .map(|a| {
            let prices = l
                .cycles
                .iter()
                .map(|(c, _, _)| {
                    let price = match a.addon.pay_type {
                        PayType::Free => Some((Decimal::ZERO, Decimal::ZERO)),
                        PayType::OneTime => a
                            .prices
                            .iter()
                            .find(|t| t.billing_cycle == BillingCycle::OneTime)
                            .or(a.prices.first())
                            .map(|t| (t.price, t.setup_fee)),
                        PayType::Recurring => a
                            .prices
                            .iter()
                            .find(|t| t.billing_cycle == *c)
                            .map(|t| (t.price, t.setup_fee)),
                    };
                    let shown = if a.addon.pay_type == PayType::OneTime {
                        BillingCycle::OneTime
                    } else {
                        *c
                    };
                    let mut p = cycle_price(ctx, shown, None, price, false);
                    p.cycle = c.as_str().to_owned();
                    p.current = Some(*c) == input.cycle;
                    p
                })
                .collect();
            AddonView {
                icon: match option_icon(None, &a.addon.name, None) {
                    i if i == "sliders" => "plus".to_owned(),
                    i => i,
                },
                id: a.addon.id.to_string(),
                name: localized(
                    &a.addon.name,
                    &a.addon.translations,
                    locale,
                    default,
                    "name",
                ),
                description: localized(
                    a.addon.description.as_deref().unwrap_or_default(),
                    &a.addon.translations,
                    locale,
                    default,
                    "description",
                ),
                prices,
                checked: input.addons.contains(&a.addon.id),
            }
        })
        .collect()
}

fn page(
    mut ctx: PageCtx,
    l: &Loaded,
    input: ConfigInput,
    errors: FormErrors,
    summary: SummaryView,
) -> ConfigurePage {
    let (locale, default) = (ctx.locale, ctx.default_locale);
    let name = localized(
        &l.product.name,
        &l.product.translations,
        locale,
        default,
        "name",
    );
    let title = ctx.tv("cart.configure.title", "name", &name);
    ctx.set_title(title);
    let (group_name, group_href) = l.group.as_ref().map_or_else(
        || (String::new(), String::new()),
        |(g, _)| {
            (
                localized(&g.name, &g.translations, locale, default, "name"),
                ctx.url(format!("/{}", g.slug)),
            )
        },
    );
    let domain_modes = match l.product.requires_domain {
        DomainRequirement::None => Vec::new(),
        DomainRequirement::Optional => vec!["none", "register", "transfer", "existing"],
        DomainRequirement::Required => vec!["register", "transfer", "existing"],
    }
    .into_iter()
    .map(|m| {
        let icon = match m {
            "register" => "plus",
            "transfer" => "refresh",
            "existing" => "check-circle",
            _ => "minus",
        };
        (
            m.to_owned(),
            ctx.t(&format!("cart.configure.domain_{m}")),
            icon,
        )
    })
    .collect();
    ConfigurePage {
        slug: l.product.slug.clone(),
        tagline: localized(
            l.product.tagline.as_deref().unwrap_or_default(),
            &l.product.translations,
            locale,
            default,
            "tagline",
        ),
        plans: plan_cards(&ctx, l, input.cycle),
        cycles: cycle_cards(&ctx, l, input.cycle),
        options: option_views(&ctx, l, &input),
        addons: addon_views(&ctx, l, &input),
        domain_modes,
        is_server: l.is_server(),
        group_name,
        group_href,
        name,
        input,
        errors,
        summary,
        oob: false,
        ctx,
    }
}

/// `GET /cart/configure/{slug}`. Query fields preselect the form (a cycle
/// from a plan card, the selections carried over by the plan switch); add-on
/// ticks are not taken from links.
pub async fn form(
    State(state): State<AppState>,
    tenant: Tenant,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let resolved = resolve_cart(&state, &tenant, &ctx, &headers, true).await?;
    let cart = resolved.require()?.clone();
    let l = load(&state, &tenant, &cart, &slug).await?;
    if l.cycles.is_empty() {
        return Ok(resolved.apply(flash::redirect(
            &ctx.url("/cart"),
            SetFlash::error(ctx.t("cart.errors.not_available")),
        )));
    }
    ctx.currency = cart.currency;
    let input = parse(&l, &q, true);
    let mut errors = FormErrors::default();
    let items = match plan(&state, &tenant, &ctx, &l, &input, &mut errors).await? {
        Some(p) if !errors.any() => p.items,
        _ => {
            let mut p = QuoteItem::product(l.product.id, input.cycle.unwrap_or(l.cycles[0].0));
            p.config_selections = Value::Object(input.selections.clone());
            vec![p]
        }
    };
    let (summary, _) = summary(&state, &tenant, &ctx, &cart, &l, items).await?;
    ctx.load_store().await?;
    let res = render(&page(ctx, &l, input, FormErrors::default(), summary))?;
    Ok(resolved.apply(res))
}

/// `GET /cart/configure/{slug}/quote` (htmx): the summary for the current
/// form state, plus the total of the phone order bar (out of band).
pub async fn live_quote(
    State(state): State<AppState>,
    tenant: Tenant,
    headers: HeaderMap,
    Path(slug): Path<String>,
    Query(q): Query<Vec<(String, String)>>,
    mut ctx: PageCtx,
) -> AppResult<Response> {
    let resolved = resolve_cart(&state, &tenant, &ctx, &headers, true).await?;
    let cart = resolved.require()?.clone();
    let l = load(&state, &tenant, &cart, &slug).await?;
    ctx.currency = cart.currency;
    let input = parse(&l, &q, false);
    let mut errors = FormErrors::default();
    let items: Vec<QuoteItem> = match plan(&state, &tenant, &ctx, &l, &input, &mut errors).await? {
        Some(p) => p
            .items
            .into_iter()
            .filter(|i| {
                !matches!(
                    i.item_type,
                    LineItemType::DomainRegister | LineItemType::DomainTransfer
                ) || !errors.has("domain")
            })
            .collect(),
        None => Vec::new(),
    };
    let summary = if items.is_empty() {
        SummaryView::failed(ctx.t("cart.errors.not_available"))
    } else {
        summary(&state, &tenant, &ctx, &cart, &l, items).await?.0
    };
    let res = render(&SummaryFragment {
        ctx,
        summary,
        oob: true,
    })?;
    Ok(resolved.apply(res))
}

/// `POST /cart/configure/{slug}`: validates and adds to the cart.
pub async fn submit(
    State(state): State<AppState>,
    tenant: Tenant,
    headers: HeaderMap,
    Path(slug): Path<String>,
    mut ctx: PageCtx,
    Form(pairs): Form<Vec<(String, String)>>,
) -> AppResult<Response> {
    let resolved = resolve_cart(&state, &tenant, &ctx, &headers, true).await?;
    let cart = resolved.require()?.clone();
    let l = load(&state, &tenant, &cart, &slug).await?;
    ctx.currency = cart.currency;
    let input = parse(&l, &pairs, false);
    let mut errors = FormErrors::default();
    let planned = plan(&state, &tenant, &ctx, &l, &input, &mut errors).await?;
    if let Some((_, name, _)) = planned.as_ref().and_then(|p| p.domain_child.as_ref()) {
        let lines = carts::cart_lines(&state.pool, tenant.id, cart.id).await?;
        if lines.iter().any(|x| {
            x.item.domain_name.as_deref() == Some(name.as_str())
                && matches!(
                    x.item.item_type,
                    LineItemType::DomainRegister | LineItemType::DomainTransfer
                )
        }) {
            errors.add(
                "domain",
                ctx.tv(
                    "cart.flash.domain_duplicate",
                    "domain",
                    hos_domains::name::to_unicode(name),
                ),
            );
        }
    }
    let (summary_view, quote) = match &planned {
        Some(p) if !errors.any() => {
            summary(&state, &tenant, &ctx, &cart, &l, p.items.clone()).await?
        }
        _ => (SummaryView::failed(String::new()), None),
    };
    let (Some(planned), Some(_), false) = (planned, quote, errors.any()) else {
        if !summary_view.error.is_empty() {
            errors.add_general(summary_view.error.clone());
        }
        ctx.load_store().await?;
        let res = render_status(
            http::StatusCode::UNPROCESSABLE_ENTITY,
            &page(ctx, &l, input, errors, summary_view),
        )?;
        return Ok(resolved.apply(res));
    };
    let cycle = input.cycle;
    let mut custom = Map::new();
    if !input.ssh_key.is_empty() {
        custom.insert("ssh_keys".into(), json!([input.ssh_key]));
    }
    let mut tx = state.pool.begin().await?;
    let parent = carts::add_item(
        &mut *tx,
        tenant.id,
        cart.id,
        &NewCartItem {
            parent_item_id: None,
            item_type: LineItemType::Product,
            product_id: Some(l.product.id),
            addon_id: None,
            domain_name: planned.hosting_domain.clone(),
            billing_cycle: cycle,
            years: None,
            quantity: 1,
            config_selections: Value::Object(input.selections.clone()),
            custom_fields: Value::Object(custom),
            hostname: (!input.hostname.is_empty()).then(|| input.hostname.clone()),
            epp_code_enc: None,
        },
    )
    .await?;
    for a in &input.addons {
        carts::add_item(
            &mut *tx,
            tenant.id,
            cart.id,
            &NewCartItem {
                parent_item_id: Some(parent.id),
                item_type: LineItemType::Addon,
                product_id: None,
                addon_id: Some(*a),
                domain_name: None,
                billing_cycle: None,
                years: None,
                quantity: 1,
                config_selections: json!({}),
                custom_fields: json!({}),
                hostname: None,
                epp_code_enc: None,
            },
        )
        .await?;
    }
    if let Some((kind, name, years)) = &planned.domain_child {
        let epp_code_enc = if *kind == LineItemType::DomainTransfer && !input.epp.is_empty() {
            Some(hos_billing::secrets::seal(
                &state.secret_box,
                &input.epp,
                &hos_billing::secrets::epp_code_aad(tenant.id, name),
            )?)
        } else {
            None
        };
        carts::add_item(
            &mut *tx,
            tenant.id,
            cart.id,
            &NewCartItem {
                parent_item_id: Some(parent.id),
                item_type: *kind,
                product_id: None,
                addon_id: None,
                domain_name: Some(name.clone()),
                billing_cycle: None,
                years: Some(*years),
                quantity: 1,
                config_selections: json!({}),
                custom_fields: json!({}),
                hostname: None,
                epp_code_enc,
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(resolved.apply(flash::redirect(
        &ctx.url("/cart"),
        SetFlash::success(ctx.tv("cart.flash.added", "name", &l.product.name)),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Decimal {
        s.parse().unwrap()
    }

    #[test]
    fn hostnames() {
        assert!(valid_hostname("vps1.example.com"));
        assert!(!valid_hostname("vps1"));
        assert!(!valid_hostname("-a.example.com"));
        assert!(!valid_hostname("a..b"));
        assert!(!valid_hostname("a_b.example.com"));
    }

    #[test]
    fn ssh_keys() {
        let k = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl user@host";
        assert!(valid_ssh_key(k));
        assert!(!valid_ssh_key("ssh-ed25519 short"));
        assert!(!valid_ssh_key(
            "rm -rf / AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9ok"
        ));
        assert!(!valid_ssh_key(&format!("{k}\nssh-rsa AAAA")));
    }

    #[test]
    fn shared_prefix_of_plan_names() {
        assert_eq!(
            shared_name_prefix(&["Object Storage 5 GB", "Object Storage 1 TB"]),
            2
        );
        assert_eq!(shared_name_prefix(&["Cloud Node 1", "Cloud Node 2"]), 0);
        assert_eq!(shared_name_prefix(&["Alpha 5 GB", "Beta 5 GB"]), 0);
        assert_eq!(shared_name_prefix(&[]), 0);
    }

    #[test]
    fn savings() {
        // 12 × 100 = 1200 → 1000 saves 16.67 % → 16.
        assert_eq!(savings_percent(dec("100"), dec("1000"), 12), Some(16));
        assert_eq!(savings_percent(dec("100"), dec("1200"), 12), None);
        assert_eq!(savings_percent(dec("100"), dec("1300"), 12), None);
        // Less than one percent is not a saving worth a badge.
        assert_eq!(savings_percent(dec("100"), dec("299.5"), 3), None);
        assert_eq!(savings_percent(dec("100"), dec("297"), 3), Some(1));
        assert_eq!(savings_percent(dec("100"), dec("100"), 1), None);
        assert_eq!(savings_percent(dec("0"), dec("100"), 12), None);
    }

    #[test]
    fn icons() {
        assert_eq!(option_icon(Some("os_template"), "OS", None), "terminal");
        assert_eq!(option_icon(None, "İşletim Sistemi", None), "terminal");
        assert_eq!(option_icon(Some("location"), "x", None), "map-pin");
        assert_eq!(option_icon(Some("extra_ipv4"), "Ek IPv4", None), "globe");
        assert_eq!(option_icon(Some("memory_mb"), "RAM", None), "layers");
        assert_eq!(option_icon(None, "Hosting", None), "sliders");
        assert_eq!(option_icon(None, "x", Some("cloud")), "cloud");
        assert_eq!(option_icon(None, "x", Some("<b>")), "sliders");
    }

    #[test]
    fn marks() {
        assert_eq!(tile_mark("Ubuntu 24.04", false), ("U".into(), false));
        assert_eq!(tile_mark("8 GB", false), (String::new(), true));
        assert_eq!(tile_mark("istanbul", true), ("İ".into(), false));
        assert_eq!(tile_mark("—", false), (String::new(), false));
    }
}
