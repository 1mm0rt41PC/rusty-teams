use mail_parser::{Address, MessageParser, MimeHeaders};

/// A message submitted over SMTP, parsed from its MIME into the fields the
/// mailbox send API needs. `bcc` is the envelope recipients that are not visible
/// in the `To`/`Cc` headers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutgoingMail {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseError {
    #[error("the submitted data is not a parseable MIME message")]
    Invalid,
    #[error("the message has no recipients")]
    NoRecipients,
}

/// Parse a raw RFC 822/MIME message. `envelope_recipients` are the `RCPT TO`
/// addresses from the SMTP session; any that are not in the visible `To`/`Cc`
/// headers become `Bcc`.
pub fn parse(raw: &[u8], envelope_recipients: &[String]) -> Result<OutgoingMail, ParseError> {
    let message = MessageParser::default()
        .parse(raw)
        .ok_or(ParseError::Invalid)?;

    let to = header_addresses(message.to());
    let cc = header_addresses(message.cc());
    let subject = message.subject().unwrap_or_default().to_owned();
    let text = message.body_text(0).map(|body| body.into_owned());
    let html = message.body_html(0).map(|body| body.into_owned());

    let visible: std::collections::HashSet<String> = to
        .iter()
        .chain(cc.iter())
        .map(|address| address.to_ascii_lowercase())
        .collect();
    let bcc: Vec<String> = envelope_recipients
        .iter()
        .filter(|address| !visible.contains(&address.to_ascii_lowercase()))
        .cloned()
        .collect();

    if to.is_empty() && cc.is_empty() && bcc.is_empty() {
        return Err(ParseError::NoRecipients);
    }

    let attachments = message
        .attachments()
        .map(|part| Attachment {
            filename: part.attachment_name().unwrap_or("attachment").to_owned(),
            content_type: part
                .content_type()
                .map(|ctype| match ctype.subtype() {
                    Some(subtype) => format!("{}/{}", ctype.ctype(), subtype),
                    None => ctype.ctype().to_owned(),
                })
                .unwrap_or_else(|| "application/octet-stream".to_owned()),
            bytes: part.contents().to_vec(),
        })
        .collect();

    Ok(OutgoingMail {
        to,
        cc,
        bcc,
        subject,
        text,
        html,
        attachments,
    })
}

fn header_addresses(address: Option<&Address>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(address) = address else {
        return out;
    };
    for addr in address.iter() {
        if let Some(email) = addr.address() {
            let email = email.trim();
            if !email.is_empty() {
                out.push(email.to_owned());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::parse;

    const SAMPLE: &[u8] = b"From: Me <me@example.com>\r\n\
To: Alice <alice@example.com>, bob@example.com\r\n\
Cc: carol@example.com\r\n\
Subject: Lunch?\r\n\
Content-Type: text/plain; charset=utf-8\r\n\
\r\n\
Shall we grab lunch at noon?\r\n";

    #[test]
    fn parses_recipients_subject_and_text() {
        let mail = parse(SAMPLE, &[]).unwrap();
        assert_eq!(mail.to, ["alice@example.com", "bob@example.com"]);
        assert_eq!(mail.cc, ["carol@example.com"]);
        assert_eq!(mail.subject, "Lunch?");
        assert_eq!(
            mail.text.as_deref().map(str::trim),
            Some("Shall we grab lunch at noon?")
        );
        assert!(mail.bcc.is_empty());
    }

    #[test]
    fn envelope_only_recipient_becomes_bcc() {
        let mail = parse(
            SAMPLE,
            &["alice@example.com".into(), "dan@example.com".into()],
        )
        .unwrap();
        // alice is already visible in To, dan is envelope-only -> Bcc.
        assert_eq!(mail.bcc, ["dan@example.com"]);
    }

    #[test]
    fn multipart_alternative_keeps_text_and_html() {
        let raw = b"To: a@example.com\r\n\
Subject: Hi\r\n\
MIME-Version: 1.0\r\n\
Content-Type: multipart/alternative; boundary=b\r\n\
\r\n\
--b\r\n\
Content-Type: text/plain\r\n\
\r\n\
plain body\r\n\
--b\r\n\
Content-Type: text/html\r\n\
\r\n\
<p>html body</p>\r\n\
--b--\r\n";
        let mail = parse(raw, &[]).unwrap();
        assert_eq!(mail.text.as_deref(), Some("plain body"));
        assert_eq!(mail.html.as_deref(), Some("<p>html body</p>"));
    }

    #[test]
    fn a_message_with_no_recipients_is_rejected() {
        let raw = b"Subject: lonely\r\n\r\nno one to send to\r\n";
        assert!(parse(raw, &[]).is_err());
    }
}
