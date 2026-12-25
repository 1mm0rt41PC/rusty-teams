//! Wires the local SMTP gateway ([`mailgw`]) to the signed-in mailbox: the
//! gateway parses a submitted message, and this sender sends it through the
//! app's Outlook token (via [`AppSource`]), so the token never leaves the app.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use store::Store;

use super::source::AppSource;

const CONFIG_KEY: &str = "mail_gateway";
/// A non-privileged default that does not clash with a real SMTP server.
const DEFAULT_PORT: u16 = 1025;
const DEFAULT_USERNAME: &str = "rustyteams";

/// Settings for the local SMTP gateway, persisted in the store (like the MCP
/// token). The password is a local secret for the mail client, not the account
/// password or the Outlook token.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MailGatewayConfig {
    pub enabled: bool,
    pub port: u16,
    pub username: String,
    pub password: String,
}

impl Default for MailGatewayConfig {
    fn default() -> Self {
        MailGatewayConfig {
            enabled: false,
            port: DEFAULT_PORT,
            username: DEFAULT_USERNAME.to_owned(),
            password: generate_password(),
        }
    }
}

impl MailGatewayConfig {
    pub fn credentials(&self) -> mailgw::Credentials {
        mailgw::Credentials::new(self.username.clone(), self.password.clone())
    }
}

/// A fresh random password (32 hex chars).
pub fn generate_password() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Load the saved config, or a default (which generates a password) the first time.
pub fn load_config(store: &Store) -> MailGatewayConfig {
    store
        .meta(CONFIG_KEY)
        .ok()
        .flatten()
        .filter(|raw| !raw.is_empty())
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save_config(store: &Store, config: &MailGatewayConfig) {
    if let Ok(raw) = serde_json::to_string(config) {
        let _ = store.set_meta(CONFIG_KEY, &raw);
    }
}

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
