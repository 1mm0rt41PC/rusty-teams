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
    /// The standard folders (resolved once), to mark special-use and drop the
    /// duplicate inbox entry.
    well_known: Arc<Mutex<Option<WellKnownFolders>>>,
}

/// The standard mail folders, mapped to what the IMAP gateway needs.
#[derive(Clone, Default)]
struct WellKnownFolders {
    /// The inbox's Graph id (listed as INBOX, never under its display name).
    inbox_id: Option<String>,
    /// Folder id -> IMAP special-use attribute (`\Sent`, `\Drafts`, ...).
    special: HashMap<String, String>,
}

impl GatewayStore {
    pub fn new(source: Arc<AppSource>) -> Self {
        GatewayStore {
            source,
            index: Arc::new(Mutex::new(HashMap::new())),
            folders: Arc::new(Mutex::new(HashMap::new())),
            well_known: Arc::new(Mutex::new(None)),
        }
    }

    /// Resolve (once, then cached) the standard folders.
    async fn well_known(&self) -> WellKnownFolders {
        if let Some(cached) = self.well_known.lock().unwrap().clone() {
            return cached;
        }
        let mut well_known = WellKnownFolders::default();
        if let Ok(map) = self.source.well_known_folders().await {
            let id_of = |role: &str| {
                map.get(role)
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            };
            well_known.inbox_id = id_of("inbox");
            for (role, attribute) in [
                ("sentitems", "\\Sent"),
                ("drafts", "\\Drafts"),
                ("archive", "\\Archive"),
                ("junkemail", "\\Junk"),
                ("deleteditems", "\\Trash"),
            ] {
                if let Some(id) = id_of(role) {
                    well_known.special.insert(id, attribute.to_owned());
                }
            }
        }
        *self.well_known.lock().unwrap() = Some(well_known.clone());
        well_known
    }

    /// Fetch the full folder tree, refresh the name->id map, and return the IMAP
    /// mailbox list. INBOX is always present (listed as "INBOX", never under its
    /// display name); the other standard folders carry their special-use flag so a
    /// client maps them to its own Sent/Drafts/... instead of showing duplicates.
    async fn load_folders(&self) -> Result<Vec<mailgw::Folder>, mailgw::StoreError> {
        let tree = self
            .source
            .folder_tree()
            .await
            .map_err(|error| mailgw::StoreError::new(error.to_string()))?;
        let rows = tree
            .get("folders")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        let well_known = self.well_known().await;
        // Every folder path (each ends with '/'), to flag which ones have children.
        let paths: Vec<String> = rows
            .iter()
            .filter_map(|row| row.get("path").and_then(|value| value.as_str()))
            .map(str::to_owned)
            .collect();
        // In Outlook the user's folders are children of the Inbox, so they come as
        // "/Boîte de réception/..."; that path prefix is rewritten to "INBOX/" so
        // they nest under INBOX instead of making a duplicate inbox node.
        let inbox_path = well_known.inbox_id.as_deref().and_then(|inbox_id| {
            rows.iter()
                .find(|row| row.get("id").and_then(|value| value.as_str()) == Some(inbox_id))
                .and_then(|row| row.get("path").and_then(|value| value.as_str()))
                .map(str::to_owned)
        });
        let under_inbox = |path: &str| {
            inbox_path
                .as_deref()
                .filter(|prefix| path.starts_with(*prefix) && path != *prefix)
                .map(|prefix| format!("INBOX/{}", path[prefix.len()..].trim_matches('/')))
        };
        let has_child = |path: &str| paths.iter().any(|other| other != path && other.starts_with(path));

        let inbox_attributes = match inbox_path.as_deref() {
            Some(prefix) if has_child(prefix) => vec!["\\HasChildren".to_owned()],
            _ => Vec::new(),
        };
        let mut folders = vec![mailgw::Folder {
            name: "INBOX".to_owned(),
            attributes: inbox_attributes,
        }];
        let mut map = self.folders.lock().unwrap();
        map.clear();
        map.insert(
            "INBOX".to_owned(),
            well_known.inbox_id.clone().unwrap_or_else(|| "inbox".to_owned()),
        );
        for row in &rows {
            let path = row.get("path").and_then(|value| value.as_str()).unwrap_or_default();
            let id = row.get("id").and_then(|value| value.as_str()).unwrap_or_default();
            if path.is_empty() || id.is_empty() {
                continue;
            }
            // The inbox is listed only as INBOX.
            if well_known.inbox_id.as_deref() == Some(id) {
                continue;
            }
            // Inbox children nest under INBOX; everything else keeps its own path.
            // "/Parent/Child/" -> "Parent/Child" (IMAP uses "/" as the separator).
            let name = under_inbox(path).unwrap_or_else(|| path.trim_matches('/').to_owned());
            if name.is_empty() {
                continue;
            }
            let mut attributes = Vec::new();
            if let Some(attribute) = well_known.special.get(id) {
                attributes.push(attribute.clone());
            }
            attributes.push(
                if has_child(path) {
                    "\\HasChildren"
                } else {
                    "\\HasNoChildren"
                }
                .to_owned(),
            );
            map.insert(name.clone(), id.to_owned());
            folders.push(mailgw::Folder { name, attributes });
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

    /// Resolve a message's Graph id (from the selected folder's index) and a
    /// destination folder's id, for COPY/MOVE.
    async fn resolve_move(
        &self,
        uid: u32,
        destination: &str,
    ) -> Result<(String, String), mailgw::StoreError> {
        let id = {
            let index = self.index.lock().unwrap();
            index.get(&uid).cloned()
        };
        let Some(id) = id else {
            return Err(mailgw::StoreError::new("unknown message"));
        };
        let dest_id = self
            .folder_id(destination)
            .await
            .unwrap_or_else(|| destination.to_owned());
        Ok((id, dest_id))
    }

    /// List a folder's messages (ascending UID) with their message ids. Used by
    /// both `open` (which also records the index) and `status` (counts only).
    async fn list_messages(
        &self,
        folder: &str,
    ) -> Result<(u32, Vec<mailgw::Message>, Vec<String>), mailgw::StoreError> {
        // INBOX is served directly; any other folder is resolved to its id first.
        let listing = if folder.eq_ignore_ascii_case("INBOX") {
            self.source.list_inbox().await
        } else {
            let Some(id) = self.folder_id(folder).await else {
                // Unknown folder: an empty, valid mailbox rather than an error.
                return Ok((1, Vec::new(), Vec::new()));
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
        Ok((uid_validity, messages, ids))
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
            well_known: self.well_known.clone(),
        }
    }
}

impl mailgw::MailStore for GatewayStore {
    async fn folders(&self) -> Result<Vec<mailgw::Folder>, mailgw::StoreError> {
        self.load_folders().await
    }

    async fn open(&self, folder: String) -> Result<mailgw::Mailbox, mailgw::StoreError> {
        let (uid_validity, messages, ids) = self.list_messages(&folder).await?;
        // Remember UID -> message id for this connection, so body() can fetch it.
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

    async fn status(&self, folder: String) -> Result<mailgw::MailboxStatus, mailgw::StoreError> {
        // Count without touching the UID->id index of the selected folder.
        let (uid_validity, messages, _ids) = self.list_messages(&folder).await?;
        let last_uid = messages.iter().map(|message| message.uid).max().unwrap_or(0);
        Ok(mailgw::MailboxStatus {
            messages: messages.len() as u32,
            recent: 0,
            uid_next: last_uid + 1,
            uid_validity,
            unseen: messages.iter().filter(|message| !message.seen).count() as u32,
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

    async fn delete_message(&self, _folder: String, uid: u32) -> Result<(), mailgw::StoreError> {
        // The selected folder's UID -> message id index was filled by open().
        let id = {
            let index = self.index.lock().unwrap();
            index.get(&uid).cloned()
        };
        let Some(id) = id else {
            return Err(mailgw::StoreError::new("unknown message"));
        };
        self.source
            .delete_mail(&id)
            .await
            .map_err(|error| mailgw::StoreError::new(error.to_string()))
    }

    async fn copy_message(
        &self,
        _folder: String,
        uid: u32,
        destination: String,
    ) -> Result<(), mailgw::StoreError> {
        let (id, dest_id) = self.resolve_move(uid, &destination).await?;
        self.source
            .copy_message(&id, &dest_id)
            .await
            .map_err(|error| mailgw::StoreError::new(error.to_string()))
    }

    async fn move_message(
        &self,
        _folder: String,
        uid: u32,
        destination: String,
    ) -> Result<(), mailgw::StoreError> {
        let (id, dest_id) = self.resolve_move(uid, &destination).await?;
        self.source
            .move_message(&id, &dest_id)
            .await
            .map_err(|error| mailgw::StoreError::new(error.to_string()))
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
