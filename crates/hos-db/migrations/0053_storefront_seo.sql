-- 0053: storefront SEO / GEO content.
--
-- * `kb_categories.intro`: a longer Markdown introduction shown on the
--   knowledge base category page, separate from the short `description`
--   (the lead in listings and the meta description). The base column holds
--   the default language; other languages go to `translations.<locale>.intro`
--   like the other category fields. Existing rows keep `null` (no intro).
-- * `/whois` gets an editable copy page merged into the route like
--   `/contact` (slug `whois`, see hos-web `routes::storefront::landing`).
--   Every existing company receives the default Turkish and English copy —
--   the same text new companies get from `hos_db::seed::site`
--   (`WHOIS_BODY_TR` / `WHOIS_BODY_EN`, kept in sync by a unit test) —
--   unless a page with the slug `whois` already exists in that language.
--   Nothing is overwritten; the owner can edit or delete the page.

alter table kb_categories add column intro text;

with t as materialized (
    select id, hf_uuid_v7() as grp from tenants
)
insert into pages (tenant_id, slug, locale, translation_group_id, title, body, template, status,
                   published_at, show_in_nav, show_in_footer, nav_order)
select t.id, 'whois', v.locale, t.grp, v.title, v.body, 'default', 'published',
       now(), false, false, 200
  from t
 cross join (values
    ('tr', 'Whois sorgulama', $whois_tr$WHOIS sorgulama, bir alan adının kayıtlı olup olmadığını, hangi kayıt kuruluşunda bulunduğunu ve kaydının ne zaman sona ereceğini gösteren bir hizmettir.

Bu sayfa sorguyu, alan adı kayıt merkezlerinin ve kayıt kuruluşlarının yayımladığı RDAP (Registration Data Access Protocol) kayıtları üzerinden yapar. Sonuçta alan adının kayıt kuruluşunu, kayıt ve bitiş tarihlerini, ad sunucularını ve durum kodlarını görürsünüz.

## WHOIS kaydında hangi bilgiler yer alır?

- **Kayıt kuruluşu:** alan adının kaydını yöneten şirket.
- **Kayıt ve bitiş tarihi:** alan adının ilk kaydedildiği ve yenilenmesi gereken tarih.
- **Ad sunucuları:** alan adının DNS kayıtlarını yayınlayan sunucular.
- **Durum kodları:** örneğin `clientTransferProhibited`, alan adının izinsiz transfere karşı kilitli olduğunu gösterir.

Alan adı sahibinin adı, adresi ve iletişim bilgileri gibi kişisel veriler, KVKK ve GDPR gibi veri koruma kuralları nedeniyle çoğu kayıtta gizlenir.

:::faq WHOIS hakkında sık sorulan sorular
### WHOIS ile RDAP arasındaki fark nedir?
RDAP, WHOIS'in yerini alan sorgulama protokolüdür. Aynı kayıt bilgilerini yapılandırılmış, makinelerin okuyabileceği bir biçimde sunar; bu sayfa sorguları RDAP ile yapar.

### İstediğim alan adı kayıtlıysa ne yapabilirim?
Kaydın bitiş tarihini not edebilir, farklı bir uzantı deneyebilir ya da kayıt kuruluşunun sunduğu iletişim kanallarıyla alan adı sahibine ulaşmayı deneyebilirsiniz.

### Sorgu sonucu neden "bilinmiyor" görünüyor?
Her kayıt merkezi RDAP hizmeti sunmaz; bazıları da yanıtladığı sorgu sayısını sınırlar. Bu durumda alan adını, uzantısından sorumlu kayıt merkezinin kendi sorgulama sayfasında kontrol edebilirsiniz.

### Sorgulama ücretli mi?
Hayır. Kötüye kullanımı önlemek için bir adresten kısa sürede yapılabilecek sorgu sayısı sınırlıdır.
:::
$whois_tr$),
    ('en', 'Whois lookup', $whois_en$A WHOIS lookup is a service that shows whether a domain name is registered, which registrar manages it and when its registration expires.

This page runs the lookup over RDAP (Registration Data Access Protocol), the structured successor of WHOIS published by domain registries and registrars. The result lists the registrar, the registration and expiry dates, the name servers and the status codes of the domain.

## What does a WHOIS record contain?

- **Registrar:** the company that manages the domain's registration.
- **Registration and expiry dates:** when the domain was first registered and when it must be renewed.
- **Name servers:** the servers that publish the domain's DNS records.
- **Status codes:** for example `clientTransferProhibited`, which means the domain is locked against unauthorised transfers.

Personal data such as the registrant's name, address and contact details is hidden in most records because of data protection rules such as the GDPR.

:::faq Frequently asked questions about WHOIS
### What is the difference between WHOIS and RDAP?
RDAP is the lookup protocol that replaces WHOIS. It returns the same registration data in a structured, machine-readable form; this page uses RDAP for its lookups.

### The domain I want is taken. What can I do?
You can note when its registration expires, try another extension, or try to reach the owner through the contact channels the registrar provides.

### Why does the lookup say the result is unknown?
Not every registry offers RDAP, and some limit how many lookups they answer. In that case, check the domain on the lookup page of the registry responsible for its extension.

### Is the lookup free?
Yes. To prevent abuse, the number of lookups from one address in a short time is limited.
:::
$whois_en$)
 ) as v (locale, title, body)
on conflict (tenant_id, locale, slug) do nothing;
