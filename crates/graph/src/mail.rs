//! Mail through the Outlook REST API (`outlook.office.com/api/v2.0`).
//!
//! The Teams web client is pre-consented, on the `outlook.office.com`
//! resource, to `Mail.Send` and `Mail.ReadWrite` (confirmed live with the
//! `outlook_token_probe`). It is *not* granted `Mail.Send`/`Mail.ReadWrite` on
//! Graph (see `mailbox.rs`), so these calls go to the Outlook REST endpoint,
//! not Graph: no extra consent, no app registration, no OWA tab.
//!
//! `outlook.office.com` matches the `office.com` domain rule in
//! `session::trusted_url::MICROSOFT_HOSTS`, so the native transport sends it.
//! Every method answers a small snake_case JSON shape ready for an agent to
//! read; the raw Outlook v2.0 JSON (PascalCase) is reshaped by the pure
//! helpers below.

use serde_json::{Value, json};
use session::{Method, Scope};

use crate::client::Graph;
use crate::error::Result;
use crate::urls::segment;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
