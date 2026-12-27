//! Mail for both the native Mail tab and the agent (MCP) tools.
//!
//! Two paths live here, by design:
//!
//! * The **Mail tab** reads the inbox through **Graph** (`inbox_unread_count`,
//!   `inbox_messages`, `mail_message`, `mark_mail_read`). The Teams client holds
//!   `Mail.ReadWrite` on Graph, so the badge, the list and the native preview
//!   ride on it, returning typed structs ([`InboxMail`], [`MailMessage`]).
//!
//! * The **agent tools** (folders, search, move, send, draft, …) go through the
//!   **Outlook REST API** (`outlook.office.com/api/v2.0`), because the Teams web
//!   client is pre-consented to `Mail.Send`/`Mail.ReadWrite` on the
//!   `outlook.office.com` resource (confirmed live with `outlook_token_probe`).
//!   They answer a small snake_case JSON shape ready for an agent to read; the
//!   raw Outlook v2.0 JSON (PascalCase) is reshaped by the pure helpers below.
//!
//! `outlook.office.com` matches the `office.com` domain rule in
//! `session::trusted_url::MICROSOFT_HOSTS`, so the native transport sends it.

use base64::prelude::{BASE64_STANDARD, Engine as _};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use session::{Method, Request, Scope};

use crate::client::Graph;
use crate::error::{Error, Result};
use crate::urls::{self, segment};

// --- Mail tab: inbox through Graph -----------------------------------------

/// The Teams client holds `Mail.ReadWrite` on Graph; a narrower `Mail.Read` is not granted to it.
const MAIL_SCOPE: &str = "Mail.ReadWrite";

/// A 200 answer that does not parse. The body is left out: it can hold a subject, a sender or
/// the text of a mail, and errors end up in the diagnostics log.
fn unexpected_shape(url: &str) -> Error {
    Error::from(session::Error::Api {
        status: 200,
        url: url.to_owned(),
        message: "unexpected response shape".to_owned(),
        body: Box::new(Value::Null),
    })
}

impl Graph {
    pub async fn inbox_unread_count(&self) -> Result<u32> {
        let url = urls::inbox_unread();
        let body = self.get(&url, &Scope::graph(MAIL_SCOPE)).await?;
        parse_unread_count(&body).ok_or_else(|| unexpected_shape(&url))
    }
}

/// Enough of an inbox message for one row of the list; `web_link` opens it in Outlook on the web.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxMail {
    pub id: String,
    pub subject: String,
    pub from_name: String,
    pub from_address: String,
    pub received: Option<DateTime<Utc>>,
    pub preview: String,
    pub is_read: bool,
    pub web_link: String,
}

const INBOX_LIST_SIZE: usize = 50;

impl Graph {
    pub async fn inbox_messages(&self) -> Result<Vec<InboxMail>> {
        let url = urls::inbox_messages(INBOX_LIST_SIZE);
        let body = self.get(&url, &Scope::graph(MAIL_SCOPE)).await?;
        if body.get("value").and_then(Value::as_array).is_none() {
            return Err(unexpected_shape(&url));
        }
        Ok(parse_inbox_messages(&body))
    }
}

/// One message opened from the list, for the native preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailMessage {
    pub id: String,
    pub subject: String,
    pub from_name: String,
    pub from_address: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub received: Option<DateTime<Utc>>,
    /// Always HTML: a plain-text body is escaped and its line breaks kept.
    pub body_html: String,
    pub has_attachments: bool,
    pub web_link: String,
}

impl Graph {
    pub async fn mail_message(&self, id: &str) -> Result<MailMessage> {
        let url = urls::mail_message_body(id);
        let body = self.get(&url, &Scope::graph(MAIL_SCOPE)).await?;
        parse_mail_message(&body).ok_or_else(|| unexpected_shape(&url))
    }

    /// The raw RFC822/MIME bytes of a message, for the local IMAP gateway's
    /// `BODY[]` fetch. Rides the Graph read path (`Mail.ReadWrite`), like
    /// [`Graph::mail_message`]; `$value` returns the message as MIME.
    pub async fn mail_mime(&self, id: &str) -> Result<Vec<u8>> {
        let url = format!("{}/$value", urls::mail_message(id));
        let response = self
            .session()
            .send(Request::binary_get(url.clone()), &Scope::graph(MAIL_SCOPE))
            .await?;
        let encoded = response
            .body
            .get("base64")
            .and_then(Value::as_str)
            .ok_or_else(|| unexpected_shape(&url))?;
        BASE64_STANDARD
            .decode(encoded)
            .map_err(|_| unexpected_shape(&url))
    }

    /// Reading the body through Graph does not mark it read, unlike opening it in Outlook.
    pub async fn mark_mail_read(&self, id: &str) -> Result<()> {
        let url = urls::mail_message(id);
        let answer = self
            .session()
            .request(
                Method::Patch,
                &url,
                &Scope::graph(MAIL_SCOPE),
                Some(json!({"isRead": true})),
            )
            .await?;
        if !answer.is_success() {
            return Err(session::Error::api(answer.status, &url, answer.body).into());
        }
        Ok(())
    }
}

// --- Agent tools: Outlook REST (outlook.office.com/api/v2.0) ----------------

const OUTLOOK: &str = "https://outlook.office.com";
const API: &str = "https://outlook.office.com/api/v2.0";
/// Read, list, search and move all ride on this one delegated scope.
const READ_WRITE: &str = "Mail.ReadWrite";
/// Fields pulled for a listing or search row (no body: keep answers small).
const SUMMARY_SELECT: &str =
    "Id,Subject,From,ToRecipients,ReceivedDateTime,IsRead,HasAttachments,BodyPreview,WebLink";
/// Page cap for a `@odata.nextLink` walk: 100 pages of 100 is 10k folders, far
/// beyond any real mailbox, and bounds the loop if the server misbehaves.
const MAX_PAGES: usize = 100;

impl Graph {
    fn mail_scope(name: &'static str) -> Scope {
        Scope::new(OUTLOOK, name)
    }

    async fn outlook_get(&self, url: &str) -> Result<Value> {
        Ok(self
            .session()
            .request(Method::Get, url, &Self::mail_scope(READ_WRITE), None)
            .await?
            .body)
    }

    /// GETs every page of a collection, following `@odata.nextLink`, and answers
    /// one `{ "value": [...] }` holding all rows. Used where completeness matters
    /// (folder listings); message listings stay a single capped page on purpose.
    /// Capped at [`MAX_PAGES`] pages so a misbehaving `nextLink` cannot loop.
    async fn outlook_get_all(&self, url: &str) -> Result<Value> {
        let mut all: Vec<Value> = Vec::new();
        let mut next = Some(url.to_owned());
        for _ in 0..MAX_PAGES {
            let Some(link) = next.take() else { break };
            let body = self.outlook_get(&link).await?;
            if let Some(rows) = body.get("value").and_then(Value::as_array) {
                all.extend(rows.iter().cloned());
            }
            next = body
                .get("@odata.nextLink")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        Ok(json!({ "value": all }))
    }

    /// The mailbox's top-level mail folders (Inbox, Archive, custom folders, …)
    /// with their ids, so an agent can file a message in the right place.
    pub async fn mail_folders(&self) -> Result<Value> {
        let url = format!(
            "{API}/me/mailfolders?$top=100&$select=Id,DisplayName,TotalItemCount,UnreadItemCount"
        );
        let body = self.outlook_get_all(&url).await?;
        Ok(json!({ "folders": reshape_folders(&body) }))
    }

    /// Every mail folder, nested ones included, each with its full path
    /// (`/Parent/Child/`), id and counts, sorted by path. One request per folder
    /// that has children, so a deep tree is several round-trips.
    pub async fn mail_folder_tree(&self) -> Result<Value> {
        const SELECT: &str = "Id,DisplayName,TotalItemCount,UnreadItemCount,ChildFolderCount";
        let mut out: Vec<Value> = Vec::new();
        // Folders left to expand: (folder id, path prefix of its children). The
        // root is `None`, whose children hang under "/".
        let mut pending: Vec<(Option<String>, String)> = vec![(None, "/".to_owned())];
        while let Some((parent, prefix)) = pending.pop() {
            let url = match &parent {
                None => format!("{API}/me/mailfolders?$top=100&$select={SELECT}"),
                Some(id) => format!(
                    "{API}/me/mailfolders/{}/childfolders?$top=100&$select={SELECT}",
                    segment(id),
                ),
            };
            let body = self.outlook_get_all(&url).await?;
            for folder in items(&body) {
                let name = folder
                    .get("DisplayName")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let id = folder.get("Id").and_then(Value::as_str).unwrap_or("");
                let path = format!("{prefix}{name}/");
                out.push(json!({
                    "id": id,
                    "path": path,
                    "total": folder.get("TotalItemCount").and_then(Value::as_i64),
                    "unread": folder.get("UnreadItemCount").and_then(Value::as_i64),
                }));
                if folder
                    .get("ChildFolderCount")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    > 0
                {
                    pending.push((Some(id.to_owned()), path));
                }
            }
        }
        out.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
        Ok(json!({ "folders": out }))
    }

    /// Resolve the ids of the standard mail folders, as `{ well-known name: id }`
    /// (e.g. `{"inbox": "...", "sentitems": "..."}`). A folder that does not exist
    /// is simply absent. Lets the IMAP gateway mark special-use folders.
    pub async fn well_known_folder_ids(&self) -> Result<Value> {
        const NAMES: [&str; 6] = [
            "inbox",
            "sentitems",
            "drafts",
            "archive",
            "junkemail",
            "deleteditems",
        ];
        let mut map = serde_json::Map::new();
        for name in NAMES {
            let url = format!("{API}/me/mailfolders/{name}?$select=Id");
            if let Ok(body) = self.outlook_get(&url).await
                && let Some(id) = body.get("Id").and_then(Value::as_str)
            {
                map.insert(name.to_owned(), json!(id));
            }
        }
        Ok(Value::Object(map))
    }

    /// Newest-first message rows of one folder (a well-known name such as
    /// `inbox`/`archive`/`sentitems`, or a folder id from [`Graph::mail_folders`]).
    /// Summary only — no body; use [`Graph::get_mail`] for the full message.
    pub async fn list_mail(&self, folder: &str, top: u32) -> Result<Value> {
        let url = format!(
            "{API}/me/mailfolders/{}/messages?$top={}&$select={SUMMARY_SELECT}\
             &$orderby=ReceivedDateTime%20desc",
            segment(folder),
            top.clamp(1, 50),
        );
        let body = self.outlook_get(&url).await?;
        Ok(json!({ "folder": folder, "messages": reshape_messages(&body) }))
    }

    /// Full-text search across the mailbox (every word a prefix). Summary rows.
    pub async fn search_mail(&self, query: &str, top: u32) -> Result<Value> {
        // $search cannot combine with $orderby; relevance order is the default.
        let url = format!(
            "{API}/me/messages?$top={}&$select={SUMMARY_SELECT}&$search={}",
            top.clamp(1, 50),
            segment(&search_expression(query)),
        );
        let body = self.outlook_get(&url).await?;
        Ok(json!({ "query": query, "messages": reshape_messages(&body) }))
    }

    /// One message in full, including its body text, by id.
    pub async fn get_mail(&self, id: &str) -> Result<Value> {
        let url = format!(
            "{API}/me/messages/{}?$select={SUMMARY_SELECT},Body,ParentFolderId",
            segment(id),
        );
        let body = self.outlook_get(&url).await?;
        Ok(reshape_message(&body, true))
    }

    /// Moves a message to another folder (well-known name or folder id). The
    /// move mints a new id, which is returned as `id`.
    pub async fn move_mail(&self, id: &str, destination: &str) -> Result<Value> {
        let moved = self
            .session()
            .request(
                Method::Post,
                &format!("{API}/me/messages/{}/move", segment(id)),
                &Self::mail_scope(READ_WRITE),
                Some(json!({ "DestinationId": destination })),
            )
            .await?
            .body;
        let new_id = moved.get("Id").and_then(Value::as_str).unwrap_or(id);
        Ok(json!({ "id": new_id, "destination": destination }))
    }

    /// Copies a message to another folder (well-known name or folder id), leaving
    /// the original in place. The copy gets a new id, returned as `id`.
    pub async fn copy_mail(&self, id: &str, destination: &str) -> Result<Value> {
        let copied = self
            .session()
            .request(
                Method::Post,
                &format!("{API}/me/messages/{}/copy", segment(id)),
                &Self::mail_scope(READ_WRITE),
                Some(json!({ "DestinationId": destination })),
            )
            .await?
            .body;
        let new_id = copied.get("Id").and_then(Value::as_str).unwrap_or(id);
        Ok(json!({ "id": new_id, "destination": destination }))
    }

    /// Deletes a message by id: Outlook moves it to Deleted Items, or removes it
    /// for good if it is already there. Used by the IMAP gateway's EXPUNGE.
    pub async fn delete_mail(&self, id: &str) -> Result<()> {
        let url = format!("{API}/me/messages/{}", segment(id));
        let answer = self
            .session()
            .request(Method::Delete, &url, &Self::mail_scope(READ_WRITE), None)
            .await?;
        if !answer.is_success() {
            return Err(session::Error::api(answer.status, &url, answer.body).into());
        }
        Ok(())
    }

    /// Creates a draft (an unsent message) in the Drafts folder and returns its
    /// id, so it can then be moved or edited. `to` are SMTP addresses.
    pub async fn create_draft(&self, to: &[String], subject: &str, body: &str) -> Result<Value> {
        let created = self
            .session()
            .request(
                Method::Post,
                &format!("{API}/me/messages"),
                &Self::mail_scope(READ_WRITE),
                Some(draft_body(to, subject, body)),
            )
            .await?
            .body;
        Ok(json!({
            "id": created.get("Id").and_then(Value::as_str),
            "subject": created.get("Subject").and_then(Value::as_str),
            "web_link": created.get("WebLink").and_then(Value::as_str),
        }))
    }

    /// Creates a top-level mail folder and returns its id and name. Outlook
    /// answers an error if a sibling folder already has that name.
    pub async fn create_mail_folder(&self, display_name: &str) -> Result<Value> {
        let created = self
            .session()
            .request(
                Method::Post,
                &format!("{API}/me/mailfolders"),
                &Self::mail_scope(READ_WRITE),
                Some(json!({ "DisplayName": display_name })),
            )
            .await?
            .body;
        Ok(json!({
            "id": created.get("Id").and_then(Value::as_str),
            "name": created.get("DisplayName").and_then(Value::as_str),
        }))
    }

    /// Sends a plain-text mail from the signed-in mailbox, saved to Sent Items.
    /// `to` are SMTP addresses. `202 Accepted`; a non-2xx is returned as error.
    pub async fn send_mail(&self, to: &[String], subject: &str, body: &str) -> Result<()> {
        self.session()
            .request(
                Method::Post,
                &format!("{API}/me/sendmail"),
                &Self::mail_scope("Mail.Send"),
                Some(sendmail_body(to, subject, body)),
            )
            .await?;
        Ok(())
    }

    /// Sends a message with Cc/Bcc, an HTML or text body and attachments (used by
    /// the local SMTP gateway, which submits whole MIME messages). Saved to Sent
    /// Items. `202 Accepted`; a non-2xx is returned as error.
    pub async fn send_message(&self, message: &OutgoingMessage) -> Result<()> {
        self.session()
            .request(
                Method::Post,
                &format!("{API}/me/sendmail"),
                &Self::mail_scope("Mail.Send"),
                Some(sendmail_rich_body(message)),
            )
            .await?;
        Ok(())
    }
}

/// A message to send through [`Graph::send_message`]. Richer than the plain
/// `send_mail`: Cc/Bcc, an HTML body, and file attachments.
#[derive(Debug, Clone, Default)]
pub struct OutgoingMessage {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub text: Option<String>,
    pub html: Option<String>,
    pub attachments: Vec<OutgoingAttachment>,
}

#[derive(Debug, Clone)]
pub struct OutgoingAttachment {
    pub filename: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// The `$search` value for a user query. Outlook needs the KQL expression
/// wrapped in double quotes and has no clean way to escape a quote inside it,
/// so embedded quotes are dropped (a phrase the user typed with quotes still
/// matches as its words). Field keywords such as `from:` are left untouched.
fn search_expression(query: &str) -> String {
    format!(
        "\"{}\"",
        query
            .replace('"', " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    )
}

/// The Outlook REST v2.0 `sendmail` payload. v2.0 is PascalCase, unlike Graph.
pub fn sendmail_body(to: &[String], subject: &str, body: &str) -> Value {
    json!({
        "Message": draft_body(to, subject, body),
        "SaveToSentItems": "true",
    })
}

/// A plain-text message resource (used as a draft, and inside `sendmail_body`).
fn draft_body(to: &[String], subject: &str, body: &str) -> Value {
    let recipients: Vec<Value> = to
        .iter()
        .map(|address| json!({ "EmailAddress": { "Address": address } }))
        .collect();
    json!({
        "Subject": subject,
        "Body": { "ContentType": "Text", "Content": body },
        "ToRecipients": recipients,
    })
}

/// The Outlook REST v2.0 `sendmail` payload for an [`OutgoingMessage`].
pub fn sendmail_rich_body(message: &OutgoingMessage) -> Value {
    json!({
        "Message": message_resource(message),
        "SaveToSentItems": "true",
    })
}

fn message_resource(message: &OutgoingMessage) -> Value {
    let recipients = |addresses: &[String]| -> Vec<Value> {
        addresses
            .iter()
            .map(|address| json!({ "EmailAddress": { "Address": address } }))
            .collect()
    };
    // Outlook takes one body; prefer HTML when the client sent both.
    let (content_type, content) = match (&message.html, &message.text) {
        (Some(html), _) => ("HTML", html.as_str()),
        (None, Some(text)) => ("Text", text.as_str()),
        (None, None) => ("Text", ""),
    };
    let mut resource = json!({
        "Subject": message.subject,
        "Body": { "ContentType": content_type, "Content": content },
        "ToRecipients": recipients(&message.to),
        "CcRecipients": recipients(&message.cc),
        "BccRecipients": recipients(&message.bcc),
    });
    if !message.attachments.is_empty() {
        let attachments: Vec<Value> = message
            .attachments
            .iter()
            .map(|attachment| {
                json!({
                    "@odata.type": "#Microsoft.OutlookServices.FileAttachment",
                    "Name": attachment.filename,
                    "ContentType": attachment.content_type,
                    "ContentBytes": BASE64_STANDARD.encode(&attachment.bytes),
                })
            })
            .collect();
        resource["Attachments"] = Value::Array(attachments);
    }
    resource
}

fn reshape_folders(body: &Value) -> Vec<Value> {
    items(body)
        .iter()
        .map(|folder| {
            json!({
                "id": folder.get("Id").and_then(Value::as_str),
                "name": folder.get("DisplayName").and_then(Value::as_str),
                "total": folder.get("TotalItemCount").and_then(Value::as_i64),
                "unread": folder.get("UnreadItemCount").and_then(Value::as_i64),
            })
        })
        .collect()
}

fn reshape_messages(body: &Value) -> Vec<Value> {
    items(body)
        .iter()
        .map(|message| reshape_message(message, false))
        .collect()
}

/// One message as a snake_case row; with `with_body` it also carries the text.
fn reshape_message(message: &Value, with_body: bool) -> Value {
    let mut row = json!({
        "id": message.get("Id").and_then(Value::as_str),
        "subject": message.get("Subject").and_then(Value::as_str),
        "from": address_of(message.get("From")),
        "to": recipients_of(message.get("ToRecipients")),
        "received": message.get("ReceivedDateTime").and_then(Value::as_str),
        "is_read": message.get("IsRead").and_then(Value::as_bool),
        "has_attachments": message.get("HasAttachments").and_then(Value::as_bool),
        "preview": message.get("BodyPreview").and_then(Value::as_str),
        "web_link": message.get("WebLink").and_then(Value::as_str),
    });
    if with_body {
        row["folder_id"] = json!(message.get("ParentFolderId").and_then(Value::as_str));
        if let Some(body) = message.get("Body") {
            row["body"] = json!(body.get("Content").and_then(Value::as_str));
            row["body_type"] = json!(body.get("ContentType").and_then(Value::as_str));
        }
    }
    row
}

fn items(body: &Value) -> &[Value] {
    body.get("value")
        .and_then(Value::as_array)
        .map_or(&[], |v| v)
}

/// `"Name <address>"`, or just the address, from an Outlook `From`/recipient.
fn address_of(recipient: Option<&Value>) -> Option<String> {
    let email = recipient?.get("EmailAddress")?;
    let address = email.get("Address").and_then(Value::as_str)?;
    match email.get("Name").and_then(Value::as_str) {
        Some(name) if !name.is_empty() && name != address => Some(format!("{name} <{address}>")),
        _ => Some(address.to_owned()),
    }
}

fn recipients_of(recipients: Option<&Value>) -> Vec<String> {
    recipients
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(|r| address_of(Some(r))).collect())
        .unwrap_or_default()
}

// --- Graph (Mail tab) parse helpers ----------------------------------------

fn text(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn sender(message: &Value) -> (String, String) {
    let sender = message.pointer("/from/emailAddress");
    let address = text(sender.and_then(|sender| sender.get("address")));
    let name = Some(text(sender.and_then(|sender| sender.get("name"))))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| address.clone());
    (name, address)
}

fn received(message: &Value) -> Option<DateTime<Utc>> {
    message
        .get("receivedDateTime")
        .and_then(Value::as_str)
        .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
        .map(|time| time.with_timezone(&Utc))
}

fn recipients(message: &Value, field: &str) -> Vec<String> {
    message
        .get(field)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|recipient| {
            let address = recipient.get("emailAddress")?;
            let name = text(address.get("name"));
            let name = if name.is_empty() {
                text(address.get("address"))
            } else {
                name
            };
            (!name.is_empty()).then_some(name)
        })
        .collect()
}

pub(crate) fn text_to_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace("\r\n", "\n")
        .split('\n')
        .collect::<Vec<_>>()
        .join("<br>")
}

pub(crate) fn parse_mail_message(message: &Value) -> Option<MailMessage> {
    let id = text(message.get("id"));
    if id.is_empty() {
        return None;
    }
    let (from_name, from_address) = sender(message);
    let content = message
        .pointer("/body/content")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let is_html = message
        .pointer("/body/contentType")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("html"));
    Some(MailMessage {
        id,
        subject: text(message.get("subject")),
        from_name,
        from_address,
        to: recipients(message, "toRecipients"),
        cc: recipients(message, "ccRecipients"),
        received: received(message),
        body_html: if is_html {
            content.to_owned()
        } else {
            text_to_html(content)
        },
        has_attachments: message
            .get("hasAttachments")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        web_link: text(message.get("webLink")),
    })
}

pub(crate) fn parse_inbox_messages(body: &Value) -> Vec<InboxMail> {
    body.get("value")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|message| {
            let id = text(message.get("id"));
            let web_link = text(message.get("webLink"));
            if id.is_empty() || web_link.is_empty() {
                return None;
            }
            let (from_name, from_address) = sender(message);
            Some(InboxMail {
                id,
                subject: text(message.get("subject")),
                from_name,
                from_address,
                received: received(message),
                preview: text(message.get("bodyPreview"))
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                is_read: message
                    .get("isRead")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                web_link,
            })
        })
        .collect()
}

pub(crate) fn parse_unread_count(body: &Value) -> Option<u32> {
    let count = body.get("unreadItemCount")?.as_u64()?;
    Some(u32::try_from(count).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    // --- Agent tools (Outlook REST) ---

    #[test]
    fn sendmail_body_has_outlook_rest_v2_shape() {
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

    #[test]
    fn rich_body_carries_cc_bcc_html_and_attachments() {
        let message = OutgoingMessage {
            to: vec!["a@b.com".to_owned()],
            cc: vec!["c@d.com".to_owned()],
            bcc: vec!["e@f.com".to_owned()],
            subject: "Hi".to_owned(),
            text: Some("plain".to_owned()),
            html: Some("<p>rich</p>".to_owned()),
            attachments: vec![OutgoingAttachment {
                filename: "note.txt".to_owned(),
                content_type: "text/plain".to_owned(),
                bytes: b"hello".to_vec(),
            }],
        };
        let body = sendmail_rich_body(&message);
        let msg = &body["Message"];
        // HTML wins when both bodies are present.
        assert_eq!(msg["Body"]["ContentType"], "HTML");
        assert_eq!(msg["Body"]["Content"], "<p>rich</p>");
        assert_eq!(msg["CcRecipients"][0]["EmailAddress"]["Address"], "c@d.com");
        assert_eq!(
            msg["BccRecipients"][0]["EmailAddress"]["Address"],
            "e@f.com"
        );
        let attachment = &msg["Attachments"][0];
        assert_eq!(
            attachment["@odata.type"],
            "#Microsoft.OutlookServices.FileAttachment"
        );
        assert_eq!(attachment["Name"], "note.txt");
        assert_eq!(attachment["ContentBytes"], BASE64_STANDARD.encode(b"hello"));
        assert_eq!(body["SaveToSentItems"], "true");
    }

    #[test]
    fn rich_body_falls_back_to_text_without_html() {
        let message = OutgoingMessage {
            to: vec!["a@b.com".to_owned()],
            subject: "Hi".to_owned(),
            text: Some("plain".to_owned()),
            ..Default::default()
        };
        let body = sendmail_rich_body(&message);
        assert_eq!(body["Message"]["Body"]["ContentType"], "Text");
        assert_eq!(body["Message"]["Body"]["Content"], "plain");
        assert!(body["Message"]["Attachments"].is_null());
    }

    #[test]
    fn draft_body_is_a_bare_message_without_the_send_wrapper() {
        let draft = draft_body(&["x@y.com".to_owned()], "Hi", "Yo");
        assert_eq!(draft["Subject"], "Hi");
        assert_eq!(draft["Body"]["Content"], "Yo");
        assert_eq!(
            draft["ToRecipients"][0]["EmailAddress"]["Address"],
            "x@y.com"
        );
        assert!(draft.get("Message").is_none());
        assert!(draft.get("SaveToSentItems").is_none());
    }

    #[test]
    fn search_expression_wraps_and_drops_embedded_quotes() {
        // Plain words: wrapped once.
        assert_eq!(search_expression("budget report"), "\"budget report\"");
        // Field keywords survive untouched.
        assert_eq!(
            search_expression("from:alice subject:invoice"),
            "\"from:alice subject:invoice\""
        );
        // A quote the user typed is dropped, so the KQL stays well-formed.
        assert_eq!(search_expression("\"status report\""), "\"status report\"");
        assert_eq!(search_expression("say \"hi\" now"), "\"say hi now\"");
        // Stray whitespace is collapsed.
        assert_eq!(search_expression("  a   b  "), "\"a b\"");
    }

    #[test]
    fn folders_are_reshaped_to_snake_case() {
        let body = json!({ "value": [
            { "Id": "AAA", "DisplayName": "Inbox", "TotalItemCount": 12, "UnreadItemCount": 3 },
        ]});
        let folders = reshape_folders(&body);
        assert_eq!(folders[0]["id"], "AAA");
        assert_eq!(folders[0]["name"], "Inbox");
        assert_eq!(folders[0]["total"], 12);
        assert_eq!(folders[0]["unread"], 3);
    }

    #[test]
    fn a_summary_row_drops_the_body_but_a_full_message_keeps_it() {
        let message = json!({
            "Id": "M1",
            "Subject": "Lunch",
            "From": { "EmailAddress": { "Name": "Ada", "Address": "ada@x.com" } },
            "ToRecipients": [ { "EmailAddress": { "Name": "", "Address": "me@x.com" } } ],
            "ReceivedDateTime": "2026-12-09T10:00:00Z",
            "IsRead": false,
            "HasAttachments": true,
            "BodyPreview": "see you",
            "WebLink": "https://outlook/owa/M1",
            "ParentFolderId": "F1",
            "Body": { "ContentType": "Text", "Content": "see you at noon" },
        });

        let summary = reshape_message(&message, false);
        assert_eq!(summary["id"], "M1");
        assert_eq!(summary["from"], "Ada <ada@x.com>");
        assert_eq!(summary["to"][0], "me@x.com");
        assert_eq!(summary["is_read"], false);
        assert_eq!(summary["has_attachments"], true);
        assert!(summary.get("body").is_none());

        let full = reshape_message(&message, true);
        assert_eq!(full["body"], "see you at noon");
        assert_eq!(full["body_type"], "Text");
        assert_eq!(full["folder_id"], "F1");
    }

    // --- Mail tab (Graph inbox) ---

    #[test]
    fn reads_the_unread_count_of_the_inbox() {
        let body = json!({
            "@odata.context": "https://graph.microsoft.com/v1.0/$metadata#users('id')/mailFolders(unreadItemCount)/$entity",
            "id": "AAMkAD",
            "unreadItemCount": 7
        });
        assert_eq!(parse_unread_count(&body), Some(7));
        assert_eq!(parse_unread_count(&json!({"unreadItemCount": 0})), Some(0));
    }

    #[test]
    fn a_body_without_a_count_is_not_a_count() {
        assert_eq!(parse_unread_count(&json!({})), None);
        assert_eq!(parse_unread_count(&json!({"unreadItemCount": "7"})), None);
        assert_eq!(parse_unread_count(&json!({"unreadItemCount": -1})), None);
    }

    #[test]
    fn reads_the_rows_of_the_inbox_list() {
        let body = json!({"value": [
            {
                "id": "AAMk1",
                "subject": " Release notes ",
                "from": {"emailAddress": {"name": "Mara Lindqvist", "address": "mara@contoso.com"}},
                "receivedDateTime": "2026-11-22T09:30:00Z",
                "bodyPreview": "Hi all,\r\n\r\nthe notes   are ready",
                "webLink": "https://outlook.office365.com/owa/?ItemID=AAMk1&exvsurl=1&viewmodel=ReadMessageItem"
            },
            {
                "id": "AAMk2",
                "subject": "",
                "isRead": true,
                "from": {"emailAddress": {"name": "", "address": "noreply@contoso.com"}},
                "receivedDateTime": "not a date",
                "webLink": "https://outlook.office365.com/owa/?ItemID=AAMk2"
            },
            {"id": "AAMk3", "subject": "no link"}
        ]});
        let mails = parse_inbox_messages(&body);
        assert_eq!(mails.len(), 2);
        assert_eq!(mails[0].subject, "Release notes");
        assert_eq!(mails[0].from_name, "Mara Lindqvist");
        assert_eq!(mails[0].preview, "Hi all, the notes are ready");
        assert_eq!(
            mails[0].received,
            Some(
                DateTime::parse_from_rfc3339("2026-11-22T09:30:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        assert!(!mails[0].is_read);
        assert!(mails[1].is_read);
        assert_eq!(mails[1].from_name, "noreply@contoso.com");
        assert_eq!(mails[1].received, None);
        assert_eq!(parse_inbox_messages(&json!({})), Vec::new());
    }

    #[test]
    fn the_list_url_takes_read_and_unread_newest_first() {
        let url = urls::inbox_messages(50);
        assert!(url.contains(
            "/v1.0/me/mailFolders/inbox/messages?$orderby=receivedDateTime%20desc&$top=50&$select="
        ));
        assert!(url.contains(",isRead,"));
        assert!(!url.contains("$filter"));
        assert!(!url.contains(' '));
    }

    #[test]
    fn reads_an_opened_message_with_its_recipients_and_html_body() {
        let body = json!({
            "id": "AAMk1",
            "subject": "Release notes",
            "from": {"emailAddress": {"name": "Mara Lindqvist", "address": "mara@contoso.com"}},
            "toRecipients": [
                {"emailAddress": {"name": "Lea Schneider", "address": "lea@contoso.com"}},
                {"emailAddress": {"name": "", "address": "team@contoso.com"}}
            ],
            "ccRecipients": [],
            "receivedDateTime": "2026-11-22T09:30:00Z",
            "body": {"contentType": "html", "content": "<html><body><p>Hi <b>all</b></p></body></html>"},
            "hasAttachments": true,
            "webLink": "https://outlook.office365.com/owa/?ItemID=AAMk1"
        });
        let message = parse_mail_message(&body).unwrap();
        assert_eq!(message.to, ["Lea Schneider", "team@contoso.com"]);
        assert!(message.cc.is_empty());
        assert_eq!(
            message.body_html,
            "<html><body><p>Hi <b>all</b></p></body></html>"
        );
        assert!(message.has_attachments);
        assert_eq!(parse_mail_message(&json!({"subject": "no id"})), None);
    }

    #[test]
    fn a_plain_text_body_becomes_escaped_html() {
        let body = json!({
            "id": "AAMk2",
            "body": {"contentType": "text", "content": "a < b & c\r\nnext line"}
        });
        assert_eq!(
            parse_mail_message(&body).unwrap().body_html,
            "a &lt; b &amp; c<br>next line"
        );
    }

    #[test]
    fn message_ids_are_path_encoded() {
        assert!(urls::mail_message("AAMk+a/b=").ends_with("/v1.0/me/messages/AAMk%2Ba%2Fb%3D"));
        assert!(urls::mail_message_body("x").contains("/messages/x?$select=id,subject,from,"));
    }

    #[test]
    fn the_url_asks_only_for_the_count() {
        assert!(
            urls::inbox_unread().ends_with("/v1.0/me/mailFolders/inbox?$select=unreadItemCount")
        );
    }
}
