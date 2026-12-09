//! Outlook mail of the signed-in user (`/me/messages`, `/me/mailFolders`, `/me/sendMail`).
//!
//! Only used by the MCP agent tools; the app itself has no mail view. The Teams web app's Graph
//! token carries `Mail.ReadWrite` but not `Mail.Send` on tenants seen so far: reading, moving
//! and saving drafts work, sending is refused before any request leaves the page.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use session::{GRAPH, Method, Request, Scope};

use crate::client::Graph;
use crate::error::{Error, Result};
use crate::urls::segment;

const READ_WRITE_SCOPE: &str = "Mail.ReadWrite";
const SEND_SCOPE: &str = "Mail.Send";
const FOLDER_PAGE: usize = 100;
const SUMMARY_FIELDS: &str = "id,conversationId,parentFolderId,subject,from,toRecipients,\
receivedDateTime,bodyPreview,isRead,hasAttachments,importance,flag";
const MESSAGE_FIELDS: &str = "id,conversationId,parentFolderId,subject,from,toRecipients,\
ccRecipients,bccRecipients,replyTo,receivedDateTime,sentDateTime,bodyPreview,body,isRead,\
hasAttachments,importance,flag,webLink";
/// Graph answers the body as plain text instead of the stored HTML.
const PREFER_TEXT: (&str, &str) = ("Prefer", "outlook.body-content-type=\"text\"");

/// A message saved in the Drafts folder, to send from Outlook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedDraft {
    pub id: String,
    pub web_link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailAddress {
    pub name: Option<String>,
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailFolder {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub unread: u64,
    pub total: u64,
    pub child_folders: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailSummary {
    pub id: String,
    pub conversation_id: Option<String>,
    pub folder_id: Option<String>,
    pub subject: String,
    pub from: Option<MailAddress>,
    pub to: Vec<MailAddress>,
    pub received_at: Option<DateTime<Utc>>,
    pub preview: String,
    pub is_read: bool,
    pub has_attachments: bool,
    pub importance: Option<String>,
    pub flagged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailAttachment {
    pub name: String,
    pub size: Option<u64>,
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailDetail {
    pub summary: MailSummary,
    pub cc: Vec<MailAddress>,
    pub bcc: Vec<MailAddress>,
    pub reply_to: Vec<MailAddress>,
    pub sent_at: Option<DateTime<Utc>>,
    pub body: String,
    pub web_link: Option<String>,
    pub attachments: Vec<MailAttachment>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailListQuery {
    /// Folder id or well-known name (`inbox`, `sentitems`, ...). `None`: every folder.
    pub folder: Option<String>,
    pub top: usize,
    pub skip: usize,
    pub unread_only: bool,
    pub search: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewMail {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub html: bool,
}

impl Graph {
    pub async fn mail_folders(&self) -> Result<Vec<MailFolder>> {
        let url =
            format!("{GRAPH}/v1.0/me/mailFolders?$top={FOLDER_PAGE}&includeHiddenFolders=false");
        let body = self.get(&url, &Scope::graph(READ_WRITE_SCOPE)).await?;
        Ok(items(&body).iter().filter_map(parse_folder).collect())
    }

    pub async fn mail_messages(&self, query: &MailListQuery) -> Result<Vec<MailSummary>> {
        let url = mail_list_url(query);
        let body = self.get(&url, &Scope::graph(READ_WRITE_SCOPE)).await?;
        Ok(items(&body).iter().filter_map(parse_summary).collect())
    }

    pub async fn mail_detail(&self, message_id: &str) -> Result<MailDetail> {
        let scope = Scope::graph(READ_WRITE_SCOPE);
        let url = format!(
            "{GRAPH}/v1.0/me/messages/{}?$select={MESSAGE_FIELDS}",
            segment(message_id)
        );
        let request = Request {
            headers: vec![(PREFER_TEXT.0.to_owned(), PREFER_TEXT.1.to_owned())],
            ..Request::get(url.clone())
        };
        let body = self.session().send(request, &scope).await?.body;
        let mut message = parse_detail(&body)
            .ok_or_else(|| Error::from(session::Error::api(200, &url, body.clone())))?;
        if message.summary.has_attachments {
            let url = format!(
                "{GRAPH}/v1.0/me/messages/{}/attachments?$select=name,size,contentType",
                segment(message_id)
            );
            if let Ok(body) = self.get(&url, &scope).await {
                message.attachments = items(&body).iter().filter_map(parse_attachment).collect();
            }
        }
        Ok(message)
    }

    pub async fn send_mail(&self, mail: &NewMail) -> Result<()> {
        self.session()
            .request(
                Method::Post,
                &format!("{GRAPH}/v1.0/me/sendMail"),
                &Scope::graph(SEND_SCOPE),
                Some(send_mail_body(mail)),
            )
            .await?;
        Ok(())
    }

    /// Replies with `comment` above the quoted original, as Outlook's reply does.
    pub async fn reply_mail(&self, message_id: &str, comment: &str, reply_all: bool) -> Result<()> {
        let action = if reply_all { "replyAll" } else { "reply" };
        self.session()
            .request(
                Method::Post,
                &format!("{GRAPH}/v1.0/me/messages/{}/{action}", segment(message_id)),
                &Scope::graph(SEND_SCOPE),
                Some(json!({ "comment": comment })),
            )
            .await?;
        Ok(())
    }

    /// Saves the mail in Drafts instead of sending it (`Mail.ReadWrite`).
    pub async fn save_mail_draft(&self, mail: &NewMail) -> Result<SavedDraft> {
        let url = format!("{GRAPH}/v1.0/me/messages");
        let message = send_mail_body(mail)["message"].take();
        self.draft_from(Method::Post, &url, message).await
    }

    /// A reply with `comment` above the quoted original, saved in Drafts (`Mail.ReadWrite`).
    pub async fn save_reply_draft(
        &self,
        message_id: &str,
        comment: &str,
        reply_all: bool,
    ) -> Result<SavedDraft> {
        let action = if reply_all {
            "createReplyAll"
        } else {
            "createReply"
        };
        let url = format!("{GRAPH}/v1.0/me/messages/{}/{action}", segment(message_id));
        self.draft_from(Method::Post, &url, json!({ "comment": comment }))
            .await
    }

    async fn draft_from(&self, method: Method, url: &str, body: Value) -> Result<SavedDraft> {
        let answer = self
            .session()
            .request(method, url, &Scope::graph(READ_WRITE_SCOPE), Some(body))
            .await?;
        parse_saved_draft(&answer.body)
            .ok_or_else(|| Error::from(session::Error::api(200, url, answer.body.clone())))
    }

    /// Moves a message; Graph gives the moved copy a new id, which is returned.
    pub async fn move_mail(&self, message_id: &str, destination: &str) -> Result<String> {
        let url = format!("{GRAPH}/v1.0/me/messages/{}/move", segment(message_id));
        let answer = self
            .session()
            .request(
                Method::Post,
                &url,
                &Scope::graph(READ_WRITE_SCOPE),
                Some(json!({ "destinationId": destination })),
            )
            .await?;
        answer
            .body
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| Error::from(session::Error::api(200, &url, answer.body.clone())))
    }

    pub async fn set_mail_read_state(&self, message_id: &str, read: bool) -> Result<()> {
        self.session()
            .request(
                Method::Patch,
                &format!("{GRAPH}/v1.0/me/messages/{}", segment(message_id)),
                &Scope::graph(READ_WRITE_SCOPE),
                Some(json!({ "isRead": read })),
            )
            .await?;
        Ok(())
    }
}

pub fn mail_list_url(query: &MailListQuery) -> String {
    let base = match &query.folder {
        Some(folder) => format!("{GRAPH}/v1.0/me/mailFolders/{}/messages", segment(folder)),
        None => format!("{GRAPH}/v1.0/me/messages"),
    };
    let mut parts = vec![
        format!("$top={}", query.top.max(1)),
        format!("$select={SUMMARY_FIELDS}"),
    ];
    match query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        // Graph refuses $search together with $orderby, $filter or $skip; it ranks by date itself.
        Some(search) => {
            let quoted = format!("\"{}\"", search.replace('"', ""));
            parts.push(format!("$search={}", segment(&quoted)));
        }
        None => {
            parts.push(format!("$orderby={}", segment("receivedDateTime desc")));
            if query.unread_only {
                // Graph refuses a $filter that does not start with the $orderby property
                // ("restriction or sort order is too complex").
                parts.push(format!(
                    "$filter={}",
                    segment("receivedDateTime ge 1900-01-01T00:00:00Z and isRead eq false")
                ));
            }
            if query.skip > 0 {
                parts.push(format!("$skip={}", query.skip));
            }
        }
    }
    format!("{base}?{}", parts.join("&"))
}

fn parse_saved_draft(value: &Value) -> Option<SavedDraft> {
    Some(SavedDraft {
        id: text(value, "id")?,
        web_link: text(value, "webLink"),
    })
}

pub fn send_mail_body(mail: &NewMail) -> Value {
    json!({
        "message": {
            "subject": mail.subject,
            "body": {
                "contentType": if mail.html { "HTML" } else { "Text" },
                "content": mail.body,
            },
            "toRecipients": recipients(&mail.to),
            "ccRecipients": recipients(&mail.cc),
            "bccRecipients": recipients(&mail.bcc),
        },
        "saveToSentItems": true,
    })
}

fn recipients(addresses: &[String]) -> Vec<Value> {
    addresses
        .iter()
        .map(|address| json!({ "emailAddress": { "address": address } }))
        .collect()
}

pub(crate) fn items(body: &Value) -> &[Value] {
    body.get("value")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

pub(crate) fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

pub(crate) fn time(value: &Value, key: &str) -> Option<DateTime<Utc>> {
    value
        .get(key)
        .and_then(Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&Utc))
}

pub(crate) fn address(value: &Value) -> Option<MailAddress> {
    let email = value.get("emailAddress")?;
    let address = email.get("address").and_then(Value::as_str).unwrap_or("");
    let name = text(email, "name").filter(|name| !name.is_empty());
    if address.is_empty() && name.is_none() {
        return None;
    }
    Some(MailAddress {
        name,
        address: address.to_owned(),
    })
}

fn addresses(value: &Value, key: &str) -> Vec<MailAddress> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(address).collect())
        .unwrap_or_default()
}

fn parse_folder(value: &Value) -> Option<MailFolder> {
    let count = |key: &str| value.get(key).and_then(Value::as_u64).unwrap_or(0);
    Some(MailFolder {
        id: text(value, "id")?,
        name: text(value, "displayName").unwrap_or_default(),
        parent_id: text(value, "parentFolderId"),
        unread: count("unreadItemCount"),
        total: count("totalItemCount"),
        child_folders: count("childFolderCount"),
    })
}

pub fn parse_summary(value: &Value) -> Option<MailSummary> {
    Some(MailSummary {
        id: text(value, "id")?,
        conversation_id: text(value, "conversationId"),
        folder_id: text(value, "parentFolderId"),
        subject: text(value, "subject").unwrap_or_default(),
        from: value.get("from").and_then(address),
        to: addresses(value, "toRecipients"),
        received_at: time(value, "receivedDateTime"),
        preview: text(value, "bodyPreview").unwrap_or_default(),
        is_read: value.get("isRead").and_then(Value::as_bool).unwrap_or(true),
        has_attachments: value
            .get("hasAttachments")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        importance: text(value, "importance"),
        flagged: value
            .pointer("/flag/flagStatus")
            .and_then(Value::as_str)
            .is_some_and(|status| status == "flagged"),
    })
}

pub fn parse_detail(value: &Value) -> Option<MailDetail> {
    Some(MailDetail {
        summary: parse_summary(value)?,
        cc: addresses(value, "ccRecipients"),
        bcc: addresses(value, "bccRecipients"),
        reply_to: addresses(value, "replyTo"),
        sent_at: time(value, "sentDateTime"),
        body: value
            .pointer("/body/content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        web_link: text(value, "webLink"),
        attachments: Vec::new(),
    })
}

fn parse_attachment(value: &Value) -> Option<MailAttachment> {
    Some(MailAttachment {
        name: text(value, "name")?,
        size: value.get("size").and_then(Value::as_u64),
        content_type: text(value, "contentType"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message() -> Value {
        // Shape of GET /me/messages/{id} from the Graph v1.0 reference, demo values.
        json!({
            "id": "AAMkAD=",
            "conversationId": "AAQkAD=",
            "parentFolderId": "inbox-id",
            "subject": "Release plan",
            "from": {"emailAddress": {"name": "Ada Example", "address": "ada@example.com"}},
            "toRecipients": [{"emailAddress": {"name": "Bo", "address": "bo@example.com"}}],
            "ccRecipients": [],
            "replyTo": [],
            "receivedDateTime": "2026-11-20T09:15:00Z",
            "sentDateTime": "2026-11-20T09:14:58Z",
            "bodyPreview": "Hi Bo, here is the plan",
            "body": {"contentType": "text", "content": "Hi Bo,\nhere is the plan"},
            "isRead": false,
            "hasAttachments": true,
            "importance": "high",
            "flag": {"flagStatus": "flagged"},
            "webLink": "https://outlook.office365.com/owa/?ItemID=x"
        })
    }

    #[test]
    fn a_message_parses_with_its_people_and_body() {
        let parsed = parse_detail(&message()).unwrap();
        assert_eq!(parsed.summary.subject, "Release plan");
        assert_eq!(
            parsed.summary.from,
            Some(MailAddress {
                name: Some("Ada Example".to_owned()),
                address: "ada@example.com".to_owned()
            })
        );
        assert_eq!(parsed.summary.to[0].address, "bo@example.com");
        assert!(!parsed.summary.is_read && parsed.summary.flagged);
        assert_eq!(parsed.body, "Hi Bo,\nhere is the plan");
        assert_eq!(
            parsed.summary.received_at.unwrap().to_rfc3339(),
            "2026-11-20T09:15:00+00:00"
        );
    }

    #[test]
    fn list_urls_order_filter_and_page_unless_searching() {
        let plain = mail_list_url(&MailListQuery {
            folder: Some("inbox".to_owned()),
            top: 20,
            skip: 40,
            unread_only: true,
            search: None,
        });
        assert!(
            plain.starts_with(
                "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages?$top=20"
            )
        );
        assert!(plain.contains("$orderby=receivedDateTime%20desc"));
        assert!(plain.contains(
            "$filter=receivedDateTime%20ge%201900-01-01T00%3A00%3A00Z%20and%20isRead%20eq%20false"
        ));
        assert!(plain.contains("$skip=40"));
        let search = mail_list_url(&MailListQuery {
            folder: None,
            top: 10,
            skip: 40,
            unread_only: true,
            search: Some("release \"plan\"".to_owned()),
        });
        assert!(search.starts_with("https://graph.microsoft.com/v1.0/me/messages?"));
        assert!(search.contains("$search=%22release%20plan%22"));
        assert!(
            !search.contains("$orderby")
                && !search.contains("$skip")
                && !search.contains("$filter")
        );
    }

    #[test]
    fn a_saved_draft_keeps_its_id_and_link() {
        // Shape of POST /me/messages and /createReply answers, Graph v1.0 reference, demo values.
        let draft = parse_saved_draft(&json!({
            "id": "AAMkDraft=",
            "isDraft": true,
            "webLink": "https://outlook.office365.com/owa/?ItemID=AAMkDraft%3D&exvsurl=1&viewmodel=ReadMessageItem"
        }))
        .unwrap();
        assert_eq!(draft.id, "AAMkDraft=");
        assert!(draft.web_link.unwrap().contains("ItemID=AAMkDraft"));
        assert!(parse_saved_draft(&json!({"webLink": "x"})).is_none());
    }

    #[test]
    fn the_send_body_carries_every_recipient_list() {
        let body = send_mail_body(&NewMail {
            to: vec!["a@example.com".to_owned()],
            cc: vec!["b@example.com".to_owned()],
            bcc: Vec::new(),
            subject: "Hi".to_owned(),
            body: "Text".to_owned(),
            html: false,
        });
        assert_eq!(
            body["message"]["toRecipients"][0]["emailAddress"]["address"],
            "a@example.com"
        );
        assert_eq!(
            body["message"]["ccRecipients"][0]["emailAddress"]["address"],
            "b@example.com"
        );
        assert_eq!(body["message"]["body"]["contentType"], "Text");
        assert_eq!(body["saveToSentItems"], true);
    }
}
