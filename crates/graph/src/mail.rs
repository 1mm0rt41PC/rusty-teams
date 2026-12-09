//! Sending mail through the Outlook REST API (`outlook.office.com/api/v2.0`).
//!
//! The Teams web client is pre-consented to `Mail.Send` on the
//! `outlook.office.com` resource. It is *not* granted `Mail.Send` on Graph
//! (Graph only grants `Mail.ReadWrite`; see `mailbox.rs`), so Graph's
//! `/me/sendMail` is out. The access token the page already holds for the
//! `outlook.office.com` audience sends mail against the Outlook REST endpoint
//! instead: no Graph `Mail.Send`, no separate app registration, no OWA tab.
//!
//! `outlook.office.com` matches the `office.com` domain rule in
//! `session::trusted_url::MICROSOFT_HOSTS`, so the native transport sends it.

use serde_json::{Value, json};
use session::{Method, Scope};

use crate::client::Graph;
use crate::error::Result;

const OUTLOOK: &str = "https://outlook.office.com";
const SENDMAIL_URL: &str = "https://outlook.office.com/api/v2.0/me/sendmail";

impl Graph {
    /// Sends a plain-text mail from the signed-in mailbox via the Outlook REST
    /// API, saving it to Sent Items. `to` are SMTP addresses. The server
    /// answers `202 Accepted`; a non-2xx status is returned as an error.
    pub async fn send_mail(&self, to: &[String], subject: &str, body: &str) -> Result<()> {
        self.session()
            .request(
                Method::Post,
                SENDMAIL_URL,
                &Scope::new(OUTLOOK, "Mail.Send"),
                Some(sendmail_body(to, subject, body)),
            )
            .await?;
        Ok(())
    }
}

/// The Outlook REST v2.0 `sendmail` payload. v2.0 is PascalCase, unlike Graph.
pub fn sendmail_body(to: &[String], subject: &str, body: &str) -> Value {
    let recipients: Vec<Value> = to
        .iter()
        .map(|address| json!({ "EmailAddress": { "Address": address } }))
        .collect();
    json!({
        "Message": {
            "Subject": subject,
            "Body": { "ContentType": "Text", "Content": body },
            "ToRecipients": recipients,
        },
        "SaveToSentItems": "true",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_has_outlook_rest_v2_shape() {
        let body = sendmail_body(&["a@b.com".to_owned(), "c@d.com".to_owned()], "Hi", "Yo");
        assert_eq!(body["Message"]["Subject"], "Hi");
        assert_eq!(body["Message"]["Body"]["ContentType"], "Text");
        assert_eq!(body["Message"]["Body"]["Content"], "Yo");
        assert_eq!(body["SaveToSentItems"], "true");
        let recipients = body["Message"]["ToRecipients"].as_array().unwrap();
        assert_eq!(recipients.len(), 2);
        assert_eq!(recipients[0]["EmailAddress"]["Address"], "a@b.com");
        assert_eq!(recipients[1]["EmailAddress"]["Address"], "c@d.com");
    }
}
