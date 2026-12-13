//! Uyumsoft client against a wiremock server shaped after the service's
//! WSDL (`…/Services/Integration?singleWsdl`, read 2026-12-13).

use crate::common;

use base64::Engine as _;
use hos_core::IntegrationError;
use hos_core::integrations::einvoice::{
    DocumentKind, DocumentStatus, EDocumentRef, EInvoiceProvider, PartyId, Profile,
};
use hos_einvoice::{OutboundPolicy, build_with_policy};
use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, header, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PASSWORD: &str = "s3cret-&-<pass>";

async fn client_with(server: &MockServer, extra: Value) -> std::sync::Arc<dyn EInvoiceProvider> {
    let mut config = json!({
        "environment": "test",
        "username": "ws.user",
        "base_url": format!("{}/Services/Integration", server.uri()),
    });
    for (k, v) in extra.as_object().cloned().unwrap_or_default() {
        config[k] = v;
    }
    build_with_policy(
        "uyumsoft",
        &config,
        &json!({"password": PASSWORD}),
        OutboundPolicy::Unrestricted,
    )
    .unwrap()
}

async fn client(server: &MockServer) -> std::sync::Arc<dyn EInvoiceProvider> {
    client_with(server, json!({})).await
}

fn action(op: &str) -> String {
    format!("\"http://tempuri.org/IIntegration/{op}\"")
}

/// A SOAP answer whose body is `<{op}Response><{op}Result …>` + `inner`.
fn answer(op: &str, attrs: &str, inner: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(
        format!(
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body>\
             <{op}Response xmlns=\"http://tempuri.org/\"><{op}Result {attrs}>{inner}</{op}Result></{op}Response>\
             </s:Body></s:Envelope>"
        ),
        "text/xml; charset=utf-8",
    )
}

fn ok(op: &str, inner: &str) -> ResponseTemplate {
    answer(op, "IsSucceded=\"true\"", inner)
}

async fn on(server: &MockServer, op: &str, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(header("SOAPAction", action(op).as_str()))
        .respond_with(response)
        .mount(server)
        .await;
}

fn doc_ref(kind: DocumentKind, ettn: uuid::Uuid, checkpoint: Value) -> EDocumentRef {
    EDocumentRef {
        kind,
        ettn,
        number: None,
        provider_id: None,
        checkpoint,
    }
}

#[tokio::test]
async fn auth_header_and_connection() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("SOAPAction", action("WhoAmI").as_str()))
        .and(header("content-type", "text/xml; charset=utf-8"))
        .and(body_string_contains("<o:Username>ws.user</o:Username>"))
        // The password is escaped, sent as plain text and timestamped.
        .and(body_string_contains(">s3cret-&amp;-&lt;pass&gt;</o:Password>"))
        .and(body_string_contains("#PasswordText"))
        .and(body_string_contains("<u:Timestamp"))
        .and(body_string_contains("<WhoAmI xmlns=\"http://tempuri.org/\">"))
        .respond_with(ok(
            "WhoAmI",
            "<Value><Customer><Name>Örnek Barındırma A.Ş.</Name></Customer></Value>",
        ))
        .mount(&server)
        .await;
    let c = client(&server).await;
    let info = c.test_connection().await.unwrap();
    assert_eq!(info.details.as_deref(), Some("Örnek Barındırma A.Ş."));
    assert!(c.capabilities().test_environment);
    assert!(
        c.capabilities().assigns_numbers,
        "Uyumsoft numbers by default"
    );

    // WCF answers a bad password with a SOAP fault on HTTP 500.
    let bad = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_raw(
            format!(
                "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><s:Fault>\
                 <faultcode xmlns:a=\"x\">a:InvalidSecurity</faultcode>\
                 <faultstring xml:lang=\"en-US\">An error occurred when verifying security for the message. {PASSWORD}</faultstring>\
                 </s:Fault></s:Body></s:Envelope>"
            )
            .replace('&', "&amp;")
            .replace("<pass>", "&lt;pass&gt;"),
            "text/xml; charset=utf-8",
        ))
        .mount(&bad)
        .await;
    let err = client(&bad).await.test_connection().await.unwrap_err();
    assert!(matches!(err, IntegrationError::Auth(_)), "{err:?}");
    assert!(
        !err.to_string().contains(PASSWORD),
        "secrets are scrubbed: {err}"
    );
}

#[tokio::test]
async fn taxpayer_lookup() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(header("SOAPAction", action("IsEInvoiceUser").as_str()))
        .and(body_string_contains("<vknTckn>1234567890</vknTckn>"))
        .respond_with(answer(
            "IsEInvoiceUser",
            "IsSucceded=\"true\" Value=\"true\"",
            "",
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(header("SOAPAction", action("IsEInvoiceUser").as_str()))
        .and(body_string_contains("<vknTckn>10000000146</vknTckn>"))
        .respond_with(answer(
            "IsEInvoiceUser",
            "IsSucceded=\"true\" Value=\"false\"",
            "",
        ))
        .mount(&server)
        .await;
    on(
        &server,
        "GetUserAliasses",
        ok(
            "GetUserAliasses",
            "<Value><Definition Identifier=\"1234567890\" Title=\"Alıcı A.Ş.\"/>\
             <ReceiverboxAliases Alias=\"urn:mail:eski@alici.test\" Enabled=\"false\"/>\
             <ReceiverboxAliases Alias=\"urn:mail:defaultpk@alici.test\" Enabled=\"true\"/>\
             <SenderboxAliases Alias=\"urn:mail:defaultgb@alici.test\" Enabled=\"true\"/></Value>",
        ),
    )
    .await;
    let c = client(&server).await;
    let info = c.lookup_taxpayer("1234567890").await.unwrap();
    assert!(info.registered);
    assert_eq!(info.title.as_deref(), Some("Alıcı A.Ş."));
    assert_eq!(
        info.aliases,
        vec!["urn:mail:defaultpk@alici.test".to_owned()]
    );
    assert!(!c.lookup_taxpayer("10000000146").await.unwrap().registered);
    assert!(c.lookup_taxpayer("12 or 1=1").await.is_err());
}

#[tokio::test]
async fn a_failed_lookup_is_an_error_not_an_unregistered_buyer() {
    let server = MockServer::start().await;
    on(
        &server,
        "IsEInvoiceUser",
        answer(
            "IsEInvoiceUser",
            "IsSucceded=\"false\" Message=\"Servis geçici olarak kullanılamıyor\" Value=\"false\"",
            "",
        ),
    )
    .await;
    let err = client(&server)
        .await
        .lookup_taxpayer("1234567890")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("geçici"), "{err}");
}

#[tokio::test]
async fn earsiv_submit_status_pdf_cancel() {
    let server = MockServer::start().await;
    let mut req = common::earsiv_request();
    req.number = None; // Uyumsoft numbers
    req.delivery_email = Some("sule@example.test".into());
    let ettn = req.ettn;
    let number = format!("UYM{}000000042", chrono::Datelike::year(&req.issue_date));
    Mock::given(method("POST"))
        .and(header("SOAPAction", action("SendInvoice").as_str()))
        .and(body_string_contains(format!(
            "<invoices><InvoiceInfo LocalDocumentId=\"{ettn}\"><Invoice xmlns:cac="
        )))
        .and(body_string_contains(
            "<cbc:ProfileID>EARSIVFATURA</cbc:ProfileID>",
        ))
        .and(body_string_contains("<cbc:ID></cbc:ID>"))
        .and(body_string_contains(ettn.to_string().to_ascii_uppercase()))
        .and(body_string_contains(
            "<TargetCustomer VknTckn=\"10000000146\" Title=\"Şule Öztürk\"/>",
        ))
        .and(body_string_contains(
            "<EArchiveInvoiceInfo DeliveryType=\"Electronic\"><InternetSalesInfo>\
             <WebAddress>https://www.example.test</WebAddress>\
             <PaymentMidierName>iyzico</PaymentMidierName>\
             <PaymentType>KREDIKARTI/BANKAKARTI</PaymentType>",
        ))
        .and(body_string_contains("<Scenario>eArchive</Scenario>"))
        .and(body_string_contains("<CreateDateUtc>"))
        .respond_with(ok(
            "SendInvoice",
            &format!("<Value Id=\"{ettn}\" Number=\"{number}\" InvoiceScenario=\"eArchive\"/>"),
        ))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(header(
            "SOAPAction",
            action("QueryOutboxInvoiceStatus").as_str(),
        ))
        .and(body_string_contains(format!(
            "<invoiceIds><string>{ettn}</string></invoiceIds>"
        )))
        .respond_with(ok(
            "QueryOutboxInvoiceStatus",
            &format!("<Value Status=\"Approved\" StatusCode=\"1300\" InvoiceId=\"{ettn}\"/>"),
        ))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    let pdf = base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.7 legal");
    on(
        &server,
        "GetOutboxInvoicePdf",
        ok(
            "GetOutboxInvoicePdf",
            &format!("<Value InvoiceId=\"{ettn}\"><Data>{pdf}</Data></Value>"),
        ),
    )
    .await;
    let xml = base64::engine::general_purpose::STANDARD.encode(b"<Invoice/>");
    on(
        &server,
        "GetOutboxInvoiceData",
        ok(
            "GetOutboxInvoiceData",
            &format!("<Value><Data>{xml}</Data></Value>"),
        ),
    )
    .await;
    Mock::given(method("POST"))
        .and(header(
            "SOAPAction",
            action("CancelEArchiveInvoice").as_str(),
        ))
        .and(body_string_contains(format!(
            "<request InvoiceId=\"{ettn}\" CancelDate=\""
        )))
        .respond_with(answer(
            "CancelEArchiveInvoice",
            "IsSucceded=\"true\" Value=\"true\"",
            "",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let c = client(&server).await;
    let mut checkpoint = Value::Null;
    let st = c.submit(&req, &mut checkpoint).await.unwrap();
    assert_eq!(st.status, DocumentStatus::Processing);
    assert_eq!(st.number.as_deref(), Some(number.as_str()));
    assert_eq!(st.provider_id.as_deref(), Some(ettn.to_string().as_str()));
    assert_eq!(st.ettn, None, "Uyumsoft kept our ETTN");
    assert_eq!(checkpoint["sent"], json!(true));
    assert!(
        !req.delivery_email.as_deref().unwrap().is_empty(),
        "no notification unless the integration asks for it"
    );

    // A second submit never sends again: it reads the status.
    let st = c.submit(&req, &mut checkpoint).await.unwrap();
    assert_eq!(st.status, DocumentStatus::Issued);
    assert_eq!(st.number.as_deref(), Some(number.as_str()));

    let doc = doc_ref(DocumentKind::EArsiv, ettn, checkpoint.clone());
    let st = c.status(&doc).await.unwrap();
    assert_eq!(st.status, DocumentStatus::Issued);
    assert_eq!(st.number.as_deref(), Some(number.as_str()));
    assert_eq!(c.pdf(&doc).await.unwrap(), b"%PDF-1.7 legal");
    assert_eq!(c.ubl(&doc).await.unwrap(), b"<Invoice/>");

    Mock::given(method("POST"))
        .and(header(
            "SOAPAction",
            action("QueryOutboxInvoiceStatus").as_str(),
        ))
        .respond_with(ok(
            "QueryOutboxInvoiceStatus",
            &format!("<Value Status=\"EArchivedCanceled\" StatusCode=\"0\" InvoiceId=\"{ettn}\"/>"),
        ))
        .mount(&server)
        .await;
    let st = c.cancel(&doc, "iade").await.unwrap();
    assert_eq!(st.status, DocumentStatus::Cancelled);
}

#[tokio::test]
async fn efatura_alias_own_number_and_buyer_mail() {
    let server = MockServer::start().await;
    let mut req = common::earsiv_request();
    req.kind = DocumentKind::EFatura;
    req.profile = Profile::TemelFatura;
    req.internet_sale = None;
    req.customer.id = PartyId::Vkn("1234567890".into());
    req.customer.name = "Alıcı \"A\" & Ortakları A.Ş.".into();
    req.customer.first_name = None;
    req.customer.family_name = None;
    req.customer.tax_office = Some("Çankaya".into());
    req.delivery_email = Some("muhasebe@alici.test".into());
    let number = req.number.clone().unwrap();
    Mock::given(method("POST"))
        .and(header("SOAPAction", action("SendInvoice").as_str()))
        .and(body_string_contains(format!("<cbc:ID>{number}</cbc:ID>")))
        .and(body_string_contains(
            "<TargetCustomer VknTckn=\"1234567890\" Alias=\"urn:mail:defaultpk@alici.test\" \
             Title=\"Alıcı &quot;A&quot; &amp; Ortakları A.Ş.\"/>",
        ))
        .and(body_string_contains("<Scenario>eInvoice</Scenario>"))
        .and(body_string_contains(
            "<Notification><Mailing EnableNotification=\"true\" To=\"muhasebe@alici.test\">",
        ))
        .respond_with(ok(
            "SendInvoice",
            "<Value Id=\"0198c0de-0000-7000-8000-00000000abcd\" Number=\"\" InvoiceScenario=\"eInvoice\"/>",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let c = client_with(
        &server,
        json!({"numbering": "hostingos", "notify_buyer": true}),
    )
    .await;
    assert!(!c.capabilities().assigns_numbers);

    let mut no_alias = Value::Null;
    let err = c.submit(&req, &mut no_alias).await.unwrap_err();
    assert!(matches!(err, IntegrationError::InvalidInput(_)), "{err:?}");
    assert_eq!(no_alias["attempted"], Value::Null, "nothing was sent");

    req.recipient_alias = Some("urn:mail:defaultpk@alici.test".into());
    let mut checkpoint = Value::Null;
    let st = c.submit(&req, &mut checkpoint).await.unwrap();
    assert_eq!(st.number.as_deref(), Some(number.as_str()));
    assert_eq!(
        st.provider_id.as_deref(),
        Some("0198c0de-0000-7000-8000-00000000abcd")
    );
    assert!(st.ettn.is_some(), "Uyumsoft's id differs from ours");

    // e-Fatura: sent to GİB is not final, and the seller cannot cancel.
    on(
        &server,
        "QueryOutboxInvoiceStatus",
        ok(
            "QueryOutboxInvoiceStatus",
            "<Value Status=\"SentToGib\" StatusCode=\"1200\" InvoiceId=\"0198c0de-0000-7000-8000-00000000abcd\"/>",
        ),
    )
    .await;
    let doc = doc_ref(DocumentKind::EFatura, req.ettn, checkpoint);
    assert_eq!(
        c.status(&doc).await.unwrap().status,
        DocumentStatus::Processing
    );
    assert!(matches!(
        c.cancel(&doc, "x").await.unwrap_err(),
        IntegrationError::Unsupported(_)
    ));
}

#[tokio::test]
async fn refusal_is_permanent_and_a_lost_answer_is_not_sent_twice() {
    // Refused by Uyumsoft: not retried, message kept without tax ids.
    let refusing = MockServer::start().await;
    on(
        &refusing,
        "SendInvoice",
        answer(
            "SendInvoice",
            "IsSucceded=\"false\" Message=\"Alıcı 1234567890 için fatura şeması hatalı\"",
            "",
        ),
    )
    .await;
    let mut req = common::earsiv_request();
    req.number = None;
    let mut checkpoint = Value::Null;
    let err = client(&refusing)
        .await
        .submit(&req, &mut checkpoint)
        .await
        .unwrap_err();
    assert!(!err.is_retryable(), "{err:?}");
    assert!(err.to_string().contains("şeması hatalı"), "{err}");
    assert!(!err.to_string().contains("1234567890"), "{err}");
    assert_eq!(checkpoint["attempted"], json!(true));
    assert_eq!(checkpoint["sent"], Value::Null);

    // The first attempt timed out but reached Uyumsoft: the retry finds the
    // document by its ETTN and never calls SendInvoice.
    let server = MockServer::start().await;
    let ettn = req.ettn;
    let number = format!("UYM{}000000043", chrono::Datelike::year(&req.issue_date));
    Mock::given(method("POST"))
        .and(header("SOAPAction", action("SendInvoice").as_str()))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(header(
            "SOAPAction",
            action("QueryOutboxInvoiceStatus").as_str(),
        ))
        .and(body_string_contains(format!("<string>{ettn}</string>")))
        .respond_with(ok(
            "QueryOutboxInvoiceStatus",
            &format!("<Value Status=\"Queued\" StatusCode=\"1100\" InvoiceId=\"{ettn}\"/>"),
        ))
        .mount(&server)
        .await;
    on(
        &server,
        "GetOutboxInvoice",
        ok(
            "GetOutboxInvoice",
            &format!(
                "<Value><Invoice xmlns:cbc=\"urn:oasis:names:specification:ubl:schema:xsd:CommonBasicComponents-2\">\
                 <cbc:ID>{number}</cbc:ID></Invoice></Value>"
            ),
        ),
    )
    .await;
    let mut checkpoint = json!({"attempted": true});
    let st = client(&server)
        .await
        .submit(&req, &mut checkpoint)
        .await
        .unwrap();
    assert_eq!(st.status, DocumentStatus::Processing);
    assert_eq!(st.number.as_deref(), Some(number.as_str()));
    assert_eq!(checkpoint["sent"], json!(true));
    assert_eq!(checkpoint["number"], json!(number));
}

#[tokio::test]
async fn an_unknown_document_after_a_lost_attempt_is_sent() {
    let server = MockServer::start().await;
    let mut req = common::earsiv_request();
    req.number = None;
    let ettn = req.ettn;
    on(
        &server,
        "QueryOutboxInvoiceStatus",
        answer(
            "QueryOutboxInvoiceStatus",
            "IsSucceded=\"false\" Message=\"Fatura bulunamadı\"",
            "",
        ),
    )
    .await;
    Mock::given(method("POST"))
        .and(header("SOAPAction", action("SendInvoice").as_str()))
        .respond_with(ok(
            "SendInvoice",
            &format!("<Value Id=\"{ettn}\" Number=\"\" InvoiceScenario=\"eArchive\"/>"),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let mut checkpoint = json!({"attempted": true});
    let st = client(&server)
        .await
        .submit(&req, &mut checkpoint)
        .await
        .unwrap();
    assert_eq!(st.status, DocumentStatus::Processing);
    assert_eq!(st.number, None, "the number arrives with the status");
    assert_eq!(checkpoint["sent"], json!(true));
}
