//! Wires the local SMTP gateway ([`mailgw`]) to the signed-in mailbox: the
//! gateway parses a submitted message, and this sender sends it through the
//! app's Outlook token (via [`AppSource`]), so the token never leaves the app.

use std::sync::Arc;

use super::source::AppSource;

/// Sends messages the local SMTP gateway parsed, through the signed-in mailbox.
#[derive(Clone)]
pub struct GatewaySender {
    source: Arc<AppSource>,
}

impl GatewaySender {
    pub fn new(source: Arc<AppSource>) -> Self {
        GatewaySender { source }
    }
}

impl mailgw::MailSender for GatewaySender {
    async fn send(&self, mail: mailgw::OutgoingMail) -> Result<(), mailgw::SendError> {
        let message = graph::OutgoingMessage {
            to: mail.to,
            cc: mail.cc,
            bcc: mail.bcc,
            subject: mail.subject,
            text: mail.text,
            html: mail.html,
            attachments: mail
                .attachments
                .into_iter()
                .map(|attachment| graph::OutgoingAttachment {
                    filename: attachment.filename,
                    content_type: attachment.content_type,
                    bytes: attachment.bytes,
                })
                .collect(),
        };
        self.source
            .send_outgoing(&message)
            .await
            .map_err(|error| mailgw::SendError::new(error.to_string()))
    }
}
