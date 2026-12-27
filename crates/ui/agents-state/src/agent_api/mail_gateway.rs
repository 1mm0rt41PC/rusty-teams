//! Wires the local mail gateway ([`mailgw`]) to the signed-in mailbox: the SMTP
//! side sends through the app's Outlook token (via [`AppSource`]), and the IMAP
//! side reads the mailbox through it, so the token never leaves the app.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use store::Store;

use super::source::AppSource;

const CONFIG_KEY: &str = "mail_gateway";
/// Non-privileged defaults that do not clash with real mail servers.
const DEFAULT_PORT: u16 = 1025;
const DEFAULT_IMAP_PORT: u16 = 1143;
const DEFAULT_USERNAME: &str = "rustyteams";

/// Settings for the local mail gateway, persisted in the store (like the MCP
/// token). The password is a local secret for the mail client, not the account
/// password or the Outlook token.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MailGatewayConfig {
    pub enabled: bool,
    /// SMTP submission port.
    pub port: u16,
    /// IMAP port. `serde(default)` keeps configs saved before IMAP loadable.
    #[serde(default = "default_imap_port")]
    pub imap_port: u16,
    pub username: String,
    pub password: String,
    /// Serve SMTP over implicit TLS (the client connects with SSL/TLS).
    #[serde(default)]
    pub smtp_tls: bool,
    /// Serve IMAP over implicit TLS.
    #[serde(default)]
    pub imap_tls: bool,
    /// The self-signed certificate (PEM) the TLS listeners present. Generated on
    /// first use; the user trusts it in their mail client.
    #[serde(default)]
    pub cert_pem: String,
    /// The private key (PEM) for `cert_pem`. A local secret, like the password.
    #[serde(default)]
    pub key_pem: String,
}

fn default_imap_port() -> u16 {
    DEFAULT_IMAP_PORT
}

impl Default for MailGatewayConfig {
    fn default() -> Self {
        MailGatewayConfig {
            enabled: false,
            port: DEFAULT_PORT,
            imap_port: DEFAULT_IMAP_PORT,
            username: DEFAULT_USERNAME.to_owned(),
            password: generate_password(),
            smtp_tls: false,
            imap_tls: false,
            cert_pem: String::new(),
            key_pem: String::new(),
        }
    }
}

impl MailGatewayConfig {
    pub fn credentials(&self) -> mailgw::Credentials {
        mailgw::Credentials::new(self.username.clone(), self.password.clone())
    }

    /// Whether either side serves TLS.
    pub fn tls_enabled(&self) -> bool {
        self.smtp_tls || self.imap_tls
    }

    /// Generate and store a self-signed certificate if none is saved yet. Returns
    /// whether the config changed (so the caller persists it).
    pub fn ensure_cert(&mut self) -> bool {
        if !self.cert_pem.is_empty() && !self.key_pem.is_empty() {
            return false;
        }
        match mailgw::generate_self_signed(&["localhost".to_owned(), "127.0.0.1".to_owned()]) {
            Ok(signed) => {
                self.cert_pem = signed.cert_pem;
                self.key_pem = signed.key_pem;
                true
            }
            Err(error) => {
                log::error!("mail gateway: could not generate a certificate: {error}");
                false
            }
        }
    }

    fn tls_config(&self) -> Option<mailgw::TlsConfig> {
        if self.cert_pem.is_empty() || self.key_pem.is_empty() {
            return None;
        }
        match mailgw::server_config_from_pem(&self.cert_pem, &self.key_pem) {
            Ok(config) => Some(config),
            Err(error) => {
                log::error!("mail gateway: the TLS certificate is unusable: {error}");
                None
            }
        }
    }

    /// The TLS config for the SMTP listener, or `None` for plaintext.
    pub fn smtp_tls_config(&self) -> Option<mailgw::TlsConfig> {
        self.smtp_tls.then(|| self.tls_config()).flatten()
    }

    /// The TLS config for the IMAP listener, or `None` for plaintext.
    pub fn imap_tls_config(&self) -> Option<mailgw::TlsConfig> {
        self.imap_tls.then(|| self.tls_config()).flatten()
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

/// A read-only view of the mailbox for the IMAP side. Phase 2 exposes INBOX; it
/// remembers the UID→message-id map from the last `open` so `body` can fetch the
/// raw MIME.
pub struct GatewayStore {
    source: Arc<AppSource>,
    index: Arc<Mutex<HashMap<u32, String>>>,
    /// IMAP folder name -> Graph folder id (well-known name for INBOX). Shared
    /// across connections: it is the same mailbox, and a folder created on one
    /// connection is then selectable on another.
    folders: Arc<Mutex<HashMap<String, String>>>,
}

impl GatewayStore {
    pub fn new(source: Arc<AppSource>) -> Self {
        GatewayStore {
            source,
            index: Arc::new(Mutex::new(HashMap::new())),
            folders: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Fetch the mailbox folders, refresh the name->id map, and return them as
    /// IMAP folders. INBOX is always present and listed as "INBOX".
    async fn load_folders(&self) -> Result<Vec<mailgw::Folder>, mailgw::StoreError> {
        let listing = self
            .source
            .folder_list()
            .await
            .map_err(|error| mailgw::StoreError::new(error.to_string()))?;
        let rows = listing
            .get("folders")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        let mut folders = vec![mailgw::Folder {
            name: "INBOX".to_owned(),
        }];
        let mut map = self.folders.lock().unwrap();
        map.insert("INBOX".to_owned(), "inbox".to_owned());
        for row in &rows {
            let name = row.get("name").and_then(|value| value.as_str()).unwrap_or_default();
            let id = row.get("id").and_then(|value| value.as_str()).unwrap_or_default();
            // Skip the inbox itself (listed as INBOX) and any unusable entry.
            if name.is_empty() || id.is_empty() || name.eq_ignore_ascii_case("inbox") {
                continue;
            }
            map.insert(name.to_owned(), id.to_owned());
            folders.push(mailgw::Folder {
                name: name.to_owned(),
            });
        }
        Ok(folders)
    }

    /// Resolve an IMAP folder name to a Graph folder id (or well-known name),
    /// refreshing the folder map once if it is not known yet.
    async fn folder_id(&self, name: &str) -> Option<String> {
        if let Some(id) = self.folders.lock().unwrap().get(name).cloned() {
            return Some(id);
        }
        let _ = self.load_folders().await;
        self.folders.lock().unwrap().get(name).cloned()
    }
}

impl Clone for GatewayStore {
    fn clone(&self) -> Self {
        // The gateway clones the store once per connection. Each clone gets its
        // own UID->id index so concurrent clients (mail apps open several IMAP
        // connections) never resolve a body against another connection's snapshot.
        // The folder map is shared: it describes the one mailbox.
        GatewayStore {
            source: self.source.clone(),
            index: Arc::new(Mutex::new(HashMap::new())),
            folders: self.folders.clone(),
        }
    }
}

impl mailgw::MailStore for GatewayStore {
    async fn folders(&self) -> Result<Vec<mailgw::Folder>, mailgw::StoreError> {
        self.load_folders().await
    }

    async fn open(&self, folder: String) -> Result<mailgw::Mailbox, mailgw::StoreError> {
        // INBOX is served directly; any other folder is resolved to its id first.
        let listing = if folder.eq_ignore_ascii_case("INBOX") {
            self.source.list_inbox().await
        } else {
            let Some(id) = self.folder_id(&folder).await else {
                // Unknown folder: an empty, valid mailbox rather than an error.
                return Ok(mailgw::Mailbox {
                    uid_validity: 1,
                    messages: Vec::new(),
                });
            };
            self.source.list_folder(&id, 50).await
        }
        .map_err(|error| mailgw::StoreError::new(error.to_string()))?;
        let rows = listing
            .get("messages")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();

        // list_mail returns newest first; reverse for ascending UIDs.
        let mut ids: Vec<String> = Vec::new();
        let mut messages: Vec<mailgw::Message> = Vec::new();
        for (position, row) in rows.iter().rev().enumerate() {
            let uid = (position + 1) as u32;
            let id = row
                .get("id")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_owned();
            ids.push(id);
            messages.push(mailgw::Message {
                uid,
                seen: row
                    .get("is_read")
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false),
                internal_date: row
                    .get("received")
                    .and_then(|value| value.as_str())
                    .and_then(imap_date),
                size: estimate_size(row),
                envelope: envelope_from_row(row),
            });
        }
        let uid_validity = validity_hash(&ids);
        {
            let mut index = self.index.lock().unwrap();
            index.clear();
            for (message, id) in messages.iter().zip(ids.into_iter()) {
                index.insert(message.uid, id);
            }
        }
        Ok(mailgw::Mailbox {
            uid_validity,
            messages,
        })
    }

    async fn body(&self, _folder: String, uid: u32) -> Result<Vec<u8>, mailgw::StoreError> {
        let id = {
            let index = self.index.lock().unwrap();
            index.get(&uid).cloned()
        };
        let Some(id) = id else {
            return Err(mailgw::StoreError::new("unknown message"));
        };
        self.source
            .mail_mime(&id)
            .await
            .map_err(|error| mailgw::StoreError::new(error.to_string()))
    }

    async fn create_folder(&self, name: String) -> Result<(), mailgw::StoreError> {
        let created = self
            .source
            .create_folder(&name)
            .await
            .map_err(|error| mailgw::StoreError::new(error.to_string()))?;
        // Remember the new folder so a SELECT right after CREATE resolves it.
        if let (Some(id), Some(display)) = (
            created.get("id").and_then(|value| value.as_str()),
            created.get("name").and_then(|value| value.as_str()),
        ) {
            self.folders
                .lock()
                .unwrap()
                .insert(display.to_owned(), id.to_owned());
        }
        Ok(())
    }
}

/// A stable-while-unchanged UIDVALIDITY: any change to the ordered id list
/// changes it, so a client discards stale UIDs and re-syncs. Never zero.
fn validity_hash(ids: &[String]) -> u32 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ids.hash(&mut hasher);
    (hasher.finish() as u32) | 1
}

/// Reformat an RFC3339 timestamp to IMAP INTERNALDATE (`25-Dec-2026 10:00:00 +0000`).
fn imap_date(received: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(received)
        .ok()
        .map(|date| date.format("%d-%b-%Y %H:%M:%S %z").to_string())
}

/// Reformat an RFC3339 timestamp to the RFC 2822 form an IMAP ENVELOPE date uses.
fn rfc2822_date(received: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(received)
        .ok()
        .map(|date| date.format("%a, %d %b %Y %H:%M:%S %z").to_string())
}

/// A nonzero RFC822.SIZE estimate. The real MIME size is unknown until the body
/// is fetched, and some clients treat a 0 size as an empty message and skip the
/// body download, so estimate from the summary fields rather than report 0.
fn estimate_size(row: &serde_json::Value) -> u32 {
    let field = |key| {
        row.get(key)
            .and_then(|value| value.as_str())
            .map(str::len)
            .unwrap_or(0)
    };
    (field("preview") + field("subject") + field("from") + 2048) as u32
}

fn envelope_from_row(row: &serde_json::Value) -> mailgw::Envelope {
    let from = row
        .get("from")
        .and_then(|value| value.as_str())
        .map(parse_address)
        .into_iter()
        .collect();
    let to = row
        .get("to")
        .and_then(|value| value.as_array())
        .map(|list| {
            list.iter()
                .filter_map(|value| value.as_str())
                .map(parse_address)
                .collect()
        })
        .unwrap_or_default();
    mailgw::Envelope {
        date: row
            .get("received")
            .and_then(|value| value.as_str())
            .and_then(rfc2822_date),
        subject: row
            .get("subject")
            .and_then(|value| value.as_str())
            .map(str::to_owned),
        from,
        to,
        cc: Vec::new(),
        message_id: None,
    }
}

/// Parse `Name <email>` (or a bare `email`) into an IMAP address.
fn parse_address(value: &str) -> mailgw::Address {
    let value = value.trim();
    if let Some(open) = value.find('<')
        && let Some(close) = value[open..].find('>')
    {
        let email = value[open + 1..open + close].trim().to_owned();
        let name = value[..open].trim().trim_matches('"').trim().to_owned();
        return mailgw::Address {
            name: (!name.is_empty()).then_some(name),
            email,
        };
    }
    mailgw::Address {
        name: None,
        email: value.to_owned(),
    }
}
