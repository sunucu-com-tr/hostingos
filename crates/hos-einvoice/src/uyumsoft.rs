//! Uyumsoft (private integrator, özel entegratör) — e-Fatura and e-Arşiv.
//!
//! * **Source** (read 2026-12-13): the service's own WSDL,
//!   `https://efatura.uyumsoft.com.tr/Services/Integration?singleWsdl`
//!   (67 operations; the test host publishes the same contract). Uyumsoft
//!   publishes no prose documentation, so everything the WSDL does not say
//!   is listed under *Not verified* below.
//! * **Transport**: SOAP 1.1 (`BasicHttpBinding_IIntegration`), document /
//!   literal, namespace `http://tempuri.org/`, `SOAPAction`
//!   `http://tempuri.org/IIntegration/{Operation}`.
//! * **Auth**: WS-Security `UsernameToken` (plain password) with a
//!   `Timestamp`, over HTTPS (`TransportBinding`, `HttpsToken`,
//!   `SignedSupportingTokens/UsernameToken`, `IncludeTimestamp`). The user
//!   is the web-service user Uyumsoft opens for the company.
//! * **Hosts**: live `https://efatura.uyumsoft.com.tr/Services/Integration`,
//!   test `https://efatura-test.uyumsoft.com.tr/Services/Integration`.
//!
//! Operations used: `WhoAmI`, `IsEInvoiceUser`, `GetUserAliasses`,
//! `SendInvoice`, `QueryOutboxInvoiceStatus`, `GetOutboxInvoice`,
//! `GetOutboxInvoicePdf`, `GetOutboxInvoiceData`, `CancelEArchiveInvoice`.
//!
//! The document is the UBL-TR invoice built by [`crate::ubl`], embedded as
//! `InvoiceInfo/Invoice` (that element is declared in the service namespace
//! with the UBL `InvoiceType`, so the UBL root's default namespace is
//! dropped and its `cbc:` / `cac:` children are kept as they are). HostingOS
//! decides e-Fatura or e-Arşiv itself and sends `Scenario` `eInvoice` /
//! `eArchive`, never `Automated`. Uyumsoft signs the document.
//!
//! **Numbering** is a setting of the integration: by default the invoice is
//! sent with an empty `cbc:ID` and the number Uyumsoft answers with
//! (`InvoiceIdentity/@Number`) is stored; alternatively HostingOS numbers the
//! document from the series in the e-invoice settings.
//!
//! **Retries**: the checkpoint records `attempted` before the request and
//! `sent` (with Uyumsoft's invoice id and number) after it. A retry of an
//! attempt whose answer was lost first asks `QueryOutboxInvoiceStatus` for
//! the document's ETTN and resumes from the existing document when Uyumsoft
//! knows it.
//!
//! **Not verified** (no account was available when this was written; check
//! in the test environment before going live): that Uyumsoft numbers a
//! document sent with an empty `cbc:ID`; that its invoice id equals the
//! UBL `cbc:UUID`; how an unknown id is answered by
//! `QueryOutboxInvoiceStatus`; the final status of an e-Arşiv document
//! (`Approved` and `SentToGib` are both treated as issued); the accepted
//! `PaymentType` values (GİB's e-Arşiv values are sent); whether
//! `GetOutboxInvoiceData` returns plain XML.

use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{SecondsFormat, Utc};
use hos_core::IntegrationError;
use hos_core::integrations::einvoice::{
    Capabilities, DocumentKind, DocumentState, DocumentStatus, EDocumentRef, EDocumentRequest,
    EInvoiceProvider, PaymentMethod, TaxpayerInfo,
};
use hos_core::integrations::{ConnectionInfo, FieldReader};
use hos_core::net::OutboundPolicy;
use hos_core::secret::SecretString;
use serde_json::{Value, json};
use url::Url;
use uuid::Uuid;

use crate::http::{HttpClient, MAX_API_BODY, MAX_DOCUMENT_BODY, describe_body};
use crate::ubl;
use crate::xml::{self, Element, escape};

/// `integrations.kind`.
pub const KIND: &str = hos_core::integrations::kinds::UYUMSOFT;
/// Live endpoint.
pub const LIVE_URL: &str = "https://efatura.uyumsoft.com.tr/Services/Integration";
/// Test endpoint.
pub const TEST_URL: &str = "https://efatura-test.uyumsoft.com.tr/Services/Integration";

const NS_SERVICE: &str = "http://tempuri.org/";
const NS_UBL_INVOICE: &str = "urn:oasis:names:specification:ubl:schema:xsd:Invoice-2";
const NS_SOAP: &str = "http://schemas.xmlsoap.org/soap/envelope/";
const NS_WSSE: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd";
const NS_WSU: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd";
const PASSWORD_TEXT: &str = "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordText";

/// Settings of a Uyumsoft integration.
#[derive(Debug, Clone)]
pub struct UyumsoftConfig {
    /// Service endpoint (`…/Services/Integration`).
    pub endpoint: Url,
    /// Whether this is the test environment.
    pub test: bool,
    /// Web-service user.
    pub username: String,
    /// Web-service password.
    pub password: SecretString,
    /// Uyumsoft numbers the documents (otherwise HostingOS does).
    pub provider_numbers: bool,
    /// Ask Uyumsoft to e-mail the document to the buyer.
    pub notify_buyer: bool,
    /// Send the internet-sale block with e-Arşiv documents paid online.
    pub internet_sale: bool,
    /// Request timeout.
    pub timeout: Duration,
    /// Outbound policy.
    pub outbound: OutboundPolicy,
}

impl UyumsoftConfig {
    /// From an `integrations` row.
    pub fn from_values(config: &Value, secrets: &Value) -> Result<Self, IntegrationError> {
        let c = FieldReader::config(config);
        let s = FieldReader::secrets(secrets);
        let test = c.string_or("environment", "test")? != "live";
        let endpoint = match c.opt_url("base_url")? {
            Some(u) => u,
            None => Url::parse(if test { TEST_URL } else { LIVE_URL })
                .map_err(|e| IntegrationError::Config(e.to_string()))?,
        };
        let username = c.str("username")?.trim().to_owned();
        if username.is_empty() {
            return Err(IntegrationError::Config(
                "uyumsoft: user name missing".into(),
            ));
        }
        Ok(Self {
            endpoint,
            test,
            username,
            password: s.secret("password")?,
            provider_numbers: c.string_or("numbering", "uyumsoft")? != "hostingos",
            notify_buyer: c.bool_or("notify_buyer", false)?,
            internet_sale: c.bool_or("internet_sale", true)?,
            timeout: Duration::from_secs(c.u64_or("timeout_secs", 30)?),
            outbound: OutboundPolicy::global(),
        })
    }
}

/// Uyumsoft client.
pub struct Uyumsoft {
    cfg: UyumsoftConfig,
    http: HttpClient,
}

impl std::fmt::Debug for Uyumsoft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Uyumsoft")
            .field("test", &self.cfg.test)
            .finish_non_exhaustive()
    }
}

/// ` name="escaped value"`.
fn attr(name: &str, value: &str) -> String {
    format!(" {name}=\"{}\"", escape(value))
}

/// `<name>escaped text</name>`.
fn leaf(name: &str, text: &str) -> String {
    format!("<{name}>{}</{name}>", escape(text))
}

/// `<name><string>…</string>…</name>` (`ArrayOfString`).
fn strings(name: &str, values: &[String]) -> String {
    let items: String = values.iter().map(|v| leaf("string", v)).collect();
    format!("<{name}>{items}</{name}>")
}

/// The UBL document as the content of `InvoiceInfo/Invoice`: no XML
/// declaration, root without its default namespace (the element belongs to
/// the service namespace, its children carry their own prefixes).
fn embed_invoice(ubl_xml: &str) -> Result<String, IntegrationError> {
    let bad = || IntegrationError::Other("uyumsoft: unexpected UBL document shape".into());
    let body = match ubl_xml.trim_start().strip_prefix("<?xml") {
        Some(rest) => rest.split_once("?>").ok_or_else(bad)?.1,
        None => ubl_xml,
    }
    .trim();
    let default_ns = format!(" xmlns=\"{NS_UBL_INVOICE}\"");
    if !body.starts_with("<Invoice") || body.matches(default_ns.as_str()).count() != 1 {
        return Err(bad());
    }
    let out = body.replacen(default_ns.as_str(), "", 1);
    // Every other element must be prefixed, or it would silently move into
    // the service namespace.
    let unprefixed = out.split('<').skip(1).any(|tag| {
        let name: &str = tag
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .next()
            .unwrap_or_default();
        !name.is_empty() && !name.contains(':') && name != "Invoice"
    });
    if unprefixed {
        return Err(bad());
    }
    Ok(out)
}

/// GİB's e-Arşiv payment types.
fn payment_type(method: PaymentMethod) -> &'static str {
    match method {
        PaymentMethod::Card => "KREDIKARTI/BANKAKARTI",
        PaymentMethod::BankTransfer => "EFT/HAVALE",
        PaymentMethod::Intermediary => "ODEMEARACISI",
        PaymentMethod::Other => "DIGER",
    }
}

/// `InvoiceStatus` → document status. `SentToGib` is final for e-Arşiv
/// (reported in the daily report) and intermediate for e-Fatura.
fn map_status(kind: DocumentKind, status: &str) -> DocumentStatus {
    match status {
        "Approved" | "WaitingForAprovement" => DocumentStatus::Issued,
        "SentToGib" if kind == DocumentKind::EArsiv => DocumentStatus::Issued,
        "Declined" | "Return" => DocumentStatus::Rejected,
        "Canceled" | "EArchivedCanceled" => DocumentStatus::Cancelled,
        "Error" => DocumentStatus::Failed,
        _ => DocumentStatus::Processing,
    }
}

impl Uyumsoft {
    /// New client.
    pub fn new(cfg: UyumsoftConfig) -> Result<Self, IntegrationError> {
        let http = HttpClient::new("uyumsoft", cfg.timeout, &[&cfg.password], cfg.outbound)?;
        http.check_endpoint(&cfg.endpoint)?;
        Ok(Self { cfg, http })
    }

    fn envelope(&self, operation: &str, inner: &str) -> String {
        let now = Utc::now();
        let created = now.to_rfc3339_opts(SecondsFormat::Millis, true);
        let expires =
            (now + chrono::Duration::minutes(5)).to_rfc3339_opts(SecondsFormat::Millis, true);
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
             <s:Envelope xmlns:s=\"{NS_SOAP}\"><s:Header>\
             <o:Security s:mustUnderstand=\"1\" xmlns:o=\"{NS_WSSE}\" xmlns:u=\"{NS_WSU}\">\
             <u:Timestamp u:Id=\"_0\"><u:Created>{created}</u:Created><u:Expires>{expires}</u:Expires></u:Timestamp>\
             <o:UsernameToken u:Id=\"uuid-{token}\">{user}<o:Password Type=\"{PASSWORD_TEXT}\">{password}</o:Password></o:UsernameToken>\
             </o:Security></s:Header>\
             <s:Body><{operation} xmlns=\"{NS_SERVICE}\">{inner}</{operation}></s:Body></s:Envelope>",
            token = Uuid::now_v7(),
            user = leaf("o:Username", &self.cfg.username),
            password = escape(self.cfg.password.expose_str()),
        )
    }

    /// Calls `operation` and returns its `{operation}Result` element, checked
    /// for `IsSucceded` unless `lenient`.
    async fn call(
        &self,
        operation: &'static str,
        inner: &str,
        limit: usize,
        lenient: bool,
    ) -> Result<Element, IntegrationError> {
        let req = self
            .http
            .client()
            .post(self.cfg.endpoint.clone())
            .header(reqwest::header::CONTENT_TYPE, "text/xml; charset=utf-8")
            .header(
                "SOAPAction",
                format!("\"{NS_SERVICE}IIntegration/{operation}\""),
            )
            .body(self.envelope(operation, inner));
        let resp = self.http.execute(req, operation, limit).await?;
        let parsed = std::str::from_utf8(&resp.body)
            .ok()
            .and_then(|t| xml::parse(t.trim_start_matches('\u{feff}')).ok());
        if let Some(fault) = parsed.as_ref().and_then(|r| r.find("Fault")) {
            let text = fault
                .find("faultstring")
                .map(|f| f.text().to_owned())
                .unwrap_or_default();
            let code = fault
                .find("faultcode")
                .map(|f| f.text().to_owned())
                .unwrap_or_default();
            let message = format!("uyumsoft: {}", self.http.scrub(&text));
            let lower = format!("{code} {text}").to_lowercase();
            if ["security", "authentication", "kullanıcı", "şifre", "yetki"]
                .iter()
                .any(|w| lower.contains(w))
            {
                return Err(IntegrationError::Auth(message));
            }
            return Err(IntegrationError::remote(Some(resp.status), message));
        }
        if !resp.ok() {
            return Err(self.http.status_error(&resp, ""));
        }
        let result = parsed
            .as_ref()
            .and_then(|r| r.find(&format!("{operation}Result")))
            .cloned()
            .ok_or_else(|| {
                IntegrationError::remote(
                    Some(resp.status),
                    format!(
                        "uyumsoft: {operation} returned {}",
                        describe_body(&resp.body)
                    ),
                )
            })?;
        if !lenient && result.attr("IsSucceded") != Some("true") {
            return Err(self.refused(operation, &result));
        }
        Ok(result)
    }

    /// `IsSucceded="false"`: Uyumsoft refused the request (not retried).
    fn refused(&self, operation: &str, result: &Element) -> IntegrationError {
        let message = result.attr("Message").unwrap_or_default().trim();
        IntegrationError::remote(
            None,
            if message.is_empty() {
                format!("uyumsoft: {operation} was refused")
            } else {
                format!("uyumsoft: {}", self.http.scrub(message))
            },
        )
    }

    /// Status entry of `ids` (the first one Uyumsoft knows), if any.
    async fn status_entry(&self, ids: &[String]) -> Result<Option<Element>, IntegrationError> {
        let result = self
            .call(
                "QueryOutboxInvoiceStatus",
                &strings("invoiceIds", ids),
                MAX_API_BODY,
                true,
            )
            .await?;
        if result.attr("IsSucceded") != Some("true") {
            return Ok(None);
        }
        Ok(result
            .children_named("Value")
            .find(|v| {
                v.attr("Status")
                    .is_some_and(|s| !s.is_empty() && s != "NotPrepared")
            })
            .cloned())
    }

    fn state_of(&self, kind: DocumentKind, entry: &Element, fallback_id: &str) -> DocumentState {
        let status = map_status(kind, entry.attr("Status").unwrap_or_default());
        let mut st = DocumentState::new(status);
        st.provider_id = Some(
            entry
                .attr("InvoiceId")
                .filter(|i| !i.is_empty())
                .unwrap_or(fallback_id)
                .to_owned(),
        );
        if matches!(status, DocumentStatus::Failed | DocumentStatus::Rejected) {
            st.message = entry
                .attr("Message")
                .filter(|m| !m.trim().is_empty())
                .map(|m| self.http.scrub(m));
        }
        st
    }

    /// The legal number of a document (`GetOutboxInvoice` → `cbc:ID`).
    async fn number_of(&self, id: &str) -> Option<String> {
        let result = self
            .call(
                "GetOutboxInvoice",
                &leaf("invoiceId", id),
                MAX_DOCUMENT_BODY,
                false,
            )
            .await
            .ok()?;
        let number = result.path(&["Value", "Invoice", "ID"])?.text();
        crate::codes::is_legal_number(number).then(|| number.to_owned())
    }

    async fn state(
        &self,
        kind: DocumentKind,
        id: &str,
        known_number: Option<&str>,
    ) -> Result<DocumentState, IntegrationError> {
        let entry = self.status_entry(&[id.to_owned()]).await?.ok_or_else(|| {
            IntegrationError::NotFound("uyumsoft: the document is not in the outbox".into())
        })?;
        let mut st = self.state_of(kind, &entry, id);
        st.number = match known_number {
            Some(n) => Some(n.to_owned()),
            None if st.status == DocumentStatus::Issued => self.number_of(id).await,
            None => None,
        };
        Ok(st)
    }

    fn id_of(document: &EDocumentRef) -> String {
        document
            .provider_id
            .clone()
            .filter(|i| !i.is_empty())
            .or_else(|| document.checkpoint["id"].as_str().map(str::to_owned))
            .unwrap_or_else(|| document.ettn.to_string())
    }

    fn invoice_info(&self, request: &EDocumentRequest) -> Result<String, IntegrationError> {
        let today = (Utc::now() + chrono::Duration::hours(3)).date_naive();
        let ubl_xml = if self.cfg.provider_numbers {
            ubl::to_xml_unnumbered(request, today)
        } else {
            ubl::to_xml(request, today)
        }
        .map_err(|e| IntegrationError::InvalidInput(e.to_string()))?;
        let mut out = format!(
            "<InvoiceInfo{}>{}",
            attr("LocalDocumentId", &request.ettn.to_string()),
            embed_invoice(&ubl_xml)?
        );
        out.push_str("<TargetCustomer");
        out.push_str(&attr("VknTckn", request.customer.id.value()));
        if request.kind == DocumentKind::EFatura {
            let alias = request.recipient_alias.as_deref().ok_or_else(|| {
                IntegrationError::InvalidInput("uyumsoft: recipient alias missing".into())
            })?;
            out.push_str(&attr("Alias", alias));
        }
        out.push_str(&attr("Title", &request.customer.name));
        out.push_str("/>");
        if request.kind == DocumentKind::EArsiv {
            out.push_str("<EArchiveInvoiceInfo DeliveryType=\"Electronic\">");
            if let Some(sale) = request
                .internet_sale
                .as_ref()
                .filter(|_| self.cfg.internet_sale)
            {
                out.push_str("<InternetSalesInfo>");
                out.push_str(&leaf("WebAddress", &sale.website));
                out.push_str(&leaf(
                    "PaymentMidierName",
                    sale.payment_platform.as_deref().unwrap_or("-"),
                ));
                out.push_str(&leaf("PaymentType", payment_type(sale.payment_method)));
                out.push_str(&leaf(
                    "PaymentDate",
                    &format!("{}T00:00:00", sale.payment_date.format("%Y-%m-%d")),
                ));
                out.push_str("</InternetSalesInfo>");
            }
            out.push_str("</EArchiveInvoiceInfo>");
        }
        out.push_str(&leaf(
            "Scenario",
            match request.kind {
                DocumentKind::EFatura => "eInvoice",
                DocumentKind::EArsiv => "eArchive",
            },
        ));
        if self.cfg.notify_buyer
            && let Some(to) = request.delivery_email.as_deref().filter(|e| !e.is_empty())
        {
            out.push_str(&format!(
                "<Notification><Mailing EnableNotification=\"true\"{}>\
                 <Attachment Xml=\"true\" Pdf=\"true\" Html=\"false\" AdditionalDocuments=\"false\"/>\
                 </Mailing></Notification>",
                attr("To", to)
            ));
        }
        out.push_str(&leaf(
            "CreateDateUtc",
            &Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        ));
        out.push_str("</InvoiceInfo>");
        Ok(out)
    }

    async fn document(
        &self,
        operation: &'static str,
        document: &EDocumentRef,
    ) -> Result<Vec<u8>, IntegrationError> {
        let result = self
            .call(
                operation,
                &leaf("invoiceId", &Self::id_of(document)),
                MAX_DOCUMENT_BODY,
                false,
            )
            .await?;
        let data: String = result
            .path(&["Value", "Data"])
            .map(|d| d.text().split_whitespace().collect())
            .unwrap_or_default();
        base64::engine::general_purpose::STANDARD
            .decode(data.as_bytes())
            .ok()
            .filter(|b| !b.is_empty())
            .ok_or_else(|| {
                IntegrationError::remote(
                    None,
                    format!("uyumsoft: {operation} returned no document"),
                )
            })
    }
}

#[async_trait]
impl EInvoiceProvider for Uyumsoft {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            cancel_earsiv: true,
            return_invoices: true,
            ubl_download: true,
            assigns_numbers: self.cfg.provider_numbers,
            foreign_currency: true,
            test_environment: self.cfg.test,
        }
    }

    async fn test_connection(&self) -> Result<ConnectionInfo, IntegrationError> {
        let result = self.call("WhoAmI", "", MAX_API_BODY, false).await?;
        let name = result
            .path(&["Value", "Customer", "Name"])
            .map(|n| n.text().to_owned())
            .filter(|n| !n.is_empty());
        Ok(ConnectionInfo {
            server_version: Some(
                if self.cfg.test {
                    "test environment"
                } else {
                    "live"
                }
                .into(),
            ),
            details: name.map(|n| self.http.scrub(&n)),
        })
    }

    async fn lookup_taxpayer(&self, tax_id: &str) -> Result<TaxpayerInfo, IntegrationError> {
        if !matches!(tax_id.len(), 10 | 11) || !tax_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(IntegrationError::InvalidInput(
                "uyumsoft: not a VKN / TCKN".into(),
            ));
        }
        let flag = self
            .call(
                "IsEInvoiceUser",
                &leaf("vknTckn", tax_id),
                MAX_API_BODY,
                false,
            )
            .await?;
        if flag.attr("Value") != Some("true") {
            return Ok(TaxpayerInfo::default());
        }
        let result = self
            .call(
                "GetUserAliasses",
                &leaf("vknTckn", tax_id),
                MAX_API_BODY,
                false,
            )
            .await?;
        let value = result.child("Value");
        let aliases: Vec<String> = value
            .map(|v| {
                v.children_named("ReceiverboxAliases")
                    .filter(|a| a.attr("Enabled") != Some("false"))
                    .filter(|a| {
                        a.attr("SystemDeleteDate")
                            .is_none_or(|d| d.trim().is_empty())
                    })
                    .filter_map(|a| a.attr("Alias"))
                    .filter(|a| !a.trim().is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        if aliases.is_empty() {
            // Registered but no usable mailbox: never fall back to e-Arşiv.
            return Err(IntegrationError::remote(
                None,
                "uyumsoft: the buyer is an e-Fatura user but no receiver alias was returned",
            ));
        }
        Ok(TaxpayerInfo {
            registered: true,
            title: value
                .and_then(|v| v.child("Definition"))
                .and_then(|d| d.attr("Title"))
                .filter(|t| !t.is_empty())
                .map(str::to_owned),
            aliases,
        })
    }

    async fn submit(
        &self,
        request: &EDocumentRequest,
        checkpoint: &mut Value,
    ) -> Result<DocumentState, IntegrationError> {
        if !checkpoint.is_object() {
            *checkpoint = json!({});
        }
        let ettn = request.ettn.to_string();
        if checkpoint["sent"] == json!(true) {
            let id = checkpoint["id"].as_str().unwrap_or(&ettn).to_owned();
            let number = checkpoint["number"].as_str().map(str::to_owned);
            return self.state(request.kind, &id, number.as_deref()).await;
        }
        if checkpoint["attempted"] == json!(true) {
            // An earlier attempt may have reached Uyumsoft without its answer
            // reaching us.
            let ids = [ettn.clone(), ettn.to_ascii_uppercase()];
            if let Some(entry) = self.status_entry(&ids).await? {
                let mut st = self.state_of(request.kind, &entry, &ettn);
                let id = st.provider_id.clone().unwrap_or_else(|| ettn.clone());
                st.number = match request.number.clone() {
                    Some(n) => Some(n),
                    None => self.number_of(&id).await,
                };
                checkpoint["sent"] = json!(true);
                checkpoint["id"] = json!(id);
                if let Some(n) = &st.number {
                    checkpoint["number"] = json!(n);
                }
                return Ok(st);
            }
        }
        let info = self.invoice_info(request)?;
        checkpoint["attempted"] = json!(true);
        let result = self
            .call(
                "SendInvoice",
                &format!("<invoices>{info}</invoices>"),
                MAX_API_BODY,
                false,
            )
            .await?;
        let identity = result.child("Value");
        let id = identity
            .and_then(|v| v.attr("Id"))
            .filter(|i| !i.trim().is_empty())
            .unwrap_or(&ettn)
            .to_owned();
        let number = identity
            .and_then(|v| v.attr("Number"))
            .filter(|n| !n.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| request.number.clone());
        checkpoint["sent"] = json!(true);
        checkpoint["id"] = json!(id);
        if let Some(n) = &number {
            checkpoint["number"] = json!(n);
        }
        let mut st = DocumentState::new(DocumentStatus::Processing);
        if let Ok(u) = Uuid::parse_str(&id)
            && u != request.ettn
        {
            st.ettn = Some(u);
        }
        st.provider_id = Some(id);
        st.number = number;
        Ok(st)
    }

    async fn status(&self, document: &EDocumentRef) -> Result<DocumentState, IntegrationError> {
        let number = document
            .number
            .clone()
            .or_else(|| document.checkpoint["number"].as_str().map(str::to_owned));
        self.state(document.kind, &Self::id_of(document), number.as_deref())
            .await
    }

    async fn pdf(&self, document: &EDocumentRef) -> Result<Vec<u8>, IntegrationError> {
        let bytes = self.document("GetOutboxInvoicePdf", document).await?;
        if !bytes.starts_with(b"%PDF") {
            return Err(IntegrationError::remote(
                None,
                format!("uyumsoft: the PDF is {}", describe_body(&bytes)),
            ));
        }
        Ok(bytes)
    }

    async fn ubl(&self, document: &EDocumentRef) -> Result<Vec<u8>, IntegrationError> {
        let bytes = self.document("GetOutboxInvoiceData", document).await?;
        let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
        if text.iter().find(|c| !c.is_ascii_whitespace()) != Some(&b'<') {
            return Err(IntegrationError::remote(
                None,
                format!("uyumsoft: the UBL is {}", describe_body(&bytes)),
            ));
        }
        Ok(bytes)
    }

    async fn cancel(
        &self,
        document: &EDocumentRef,
        _reason: &str,
    ) -> Result<DocumentState, IntegrationError> {
        if document.kind != DocumentKind::EArsiv {
            return Err(IntegrationError::Unsupported("e-Fatura cancellation"));
        }
        let id = Self::id_of(document);
        let now = (Utc::now() + chrono::Duration::hours(3)).format("%Y-%m-%dT%H:%M:%S+03:00");
        let inner = format!(
            "<request{}{}/>",
            attr("InvoiceId", &id),
            attr("CancelDate", &now.to_string())
        );
        self.call("CancelEArchiveInvoice", &inner, MAX_API_BODY, false)
            .await?;
        self.state(document.kind, &id, document.number.as_deref())
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invoice_root_moves_into_the_service_namespace() {
        let ubl = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Invoice xmlns=\"{NS_UBL_INVOICE}\" xmlns:cbc=\"urn:c\"><cbc:ID>A &amp; B</cbc:ID></Invoice>"
        );
        assert_eq!(
            embed_invoice(&ubl).unwrap(),
            "<Invoice xmlns:cbc=\"urn:c\"><cbc:ID>A &amp; B</cbc:ID></Invoice>"
        );
        let stray = format!("<Invoice xmlns=\"{NS_UBL_INVOICE}\"><ID>1</ID></Invoice>");
        assert!(embed_invoice(&stray).is_err());
        assert!(embed_invoice("<Other/>").is_err());
    }

    #[test]
    fn statuses() {
        use DocumentKind::{EArsiv, EFatura};
        assert_eq!(map_status(EFatura, "Approved"), DocumentStatus::Issued);
        assert_eq!(map_status(EFatura, "SentToGib"), DocumentStatus::Processing);
        assert_eq!(map_status(EArsiv, "SentToGib"), DocumentStatus::Issued);
        assert_eq!(map_status(EFatura, "Declined"), DocumentStatus::Rejected);
        assert_eq!(
            map_status(EArsiv, "EArchivedCanceled"),
            DocumentStatus::Cancelled
        );
        assert_eq!(map_status(EArsiv, "Error"), DocumentStatus::Failed);
        assert_eq!(map_status(EArsiv, "Queued"), DocumentStatus::Processing);
    }

    #[test]
    fn values_are_escaped() {
        assert_eq!(
            attr("Title", "A \"B\" <C>"),
            " Title=\"A &quot;B&quot; &lt;C&gt;\""
        );
        assert_eq!(leaf("x", "a&b"), "<x>a&amp;b</x>");
    }
}
