use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;
use store::{MessageRecord, Store};

pub type SourceFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, SourceError>> + Send + 'a>>;

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("rusty-teams is not connected to Teams")]
    NotConnected,
    #[error("{0} is not supported by this build")]
    Unsupported(&'static str),
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Meeting {
    pub title: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub all_day: bool,
    pub organizer: Option<String>,
    pub join_url: Option<String>,
    pub meeting_chat_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BusySlot {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PersonAvailability {
    pub email: String,
    pub busy: Vec<BusySlot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeetingDraft {
    pub subject: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub attendees: Vec<String>,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CreatedMeeting {
    pub join_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TranscriptTurn {
    pub speaker: String,
    pub start_seconds: f64,
    pub end_seconds: f64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Transcript {
    pub recording_name: Option<String>,
    pub created_at: Option<String>,
    pub turns: Vec<TranscriptTurn>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageKind {
    Inline,
    Gif,
    Sticker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImageInfo {
    pub image_id: String,
    pub kind: ImageKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReactionInfo {
    pub emoji: String,
    pub count: usize,
    pub mine: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MentionInfo {
    pub name: String,
    pub user_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileInfo {
    pub name: String,
    pub size: Option<u64>,
    #[serde(rename = "type")]
    pub file_type: Option<String>,
    pub link: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QuoteInfo {
    pub message_id: String,
    pub sender: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ForwardedInfo {
    pub message_id: String,
    pub conversation_id: Option<String>,
    pub sender: Option<String>,
    pub sender_id: Option<String>,
    pub time: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LinkInfo {
    pub url: String,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageExtras {
    pub text: String,
    pub images: Vec<ImageInfo>,
    pub reactions: Vec<ReactionInfo>,
    pub mentions: Vec<MentionInfo>,
    pub files: Vec<FileInfo>,
    pub quote: Option<QuoteInfo>,
    pub forwarded: Vec<ForwardedInfo>,
    pub cards: Vec<String>,
    pub links: Vec<LinkInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedImage {
    pub bytes: Vec<u8>,
    pub mime_type: String,
    pub kind: ImageKind,
    pub alt: Option<String>,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MailPerson {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub address: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MailFolderInfo {
    pub folder_id: String,
    pub name: String,
    pub unread: u64,
    pub total: u64,
    pub child_folders: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MailItem {
    pub message_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    pub subject: String,
    pub from: Option<MailPerson>,
    pub to: Vec<MailPerson>,
    pub received_at: Option<DateTime<Utc>>,
    pub preview: String,
    pub is_read: bool,
    pub has_attachments: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub importance: Option<String>,
    pub flagged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MailAttachmentInfo {
    pub name: String,
    pub size: Option<u64>,
    #[serde(rename = "type")]
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MailContent {
    #[serde(flatten)]
    pub item: MailItem,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cc: Vec<MailPerson>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bcc: Vec<MailPerson>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reply_to: Vec<MailPerson>,
    pub sent_at: Option<DateTime<Utc>>,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_link: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MailAttachmentInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MailFilter {
    /// Folder id or well-known name. `None`: every folder.
    pub folder: Option<String>,
    pub limit: usize,
    pub skip: usize,
    pub unread_only: bool,
    pub search: Option<String>,
}

/// What became of an email the user allowed to go out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailSent {
    Sent,
    /// The account cannot send from Rusty Teams: the email waits in Outlook Drafts.
    Draft {
        message_id: String,
        web_link: Option<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MailDraft {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub html: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EventPerson {
    #[serde(flatten)]
    pub person: MailPerson,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CalendarEntry {
    pub event_id: String,
    pub subject: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub all_day: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    pub organizer: Option<MailPerson>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attendees: Vec<EventPerson>,
    pub preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub online_meeting: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub join_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_as: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub my_response: Option<String>,
    pub is_organizer: bool,
    pub cancelled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub series_master_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_link: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct NewCalendarEvent {
    pub subject: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub all_day: bool,
    pub location: Option<String>,
    pub attendees: Vec<String>,
    pub optional_attendees: Vec<String>,
    pub body: String,
    pub online_meeting: bool,
    pub show_as: Option<String>,
    pub reminder_minutes: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CalendarEventChanges {
    pub subject: Option<String>,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub all_day: Option<bool>,
    pub location: Option<String>,
    /// The complete new list, optional and resource attendees included.
    pub attendees: Option<Vec<Invitee>>,
    pub body: Option<String>,
    pub show_as: Option<String>,
}

/// An attendee to set on an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Invitee {
    pub address: String,
    /// `required`, `optional` or `resource`.
    pub kind: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventResponse {
    Accept,
    Tentative,
    Decline,
}

pub trait TeamsSource: Send + Sync + 'static {
    fn store(&self) -> Result<Arc<Store>, SourceError>;

    fn me_id(&self) -> Option<String>;

    fn message_extras(&self, message: &MessageRecord, my_user_id: Option<&str>) -> MessageExtras;

    fn image<'a>(
        &'a self,
        message: &'a MessageRecord,
        image_id: &'a str,
        max_edge: u32,
    ) -> SourceFuture<'a, EncodedImage>;

    fn reaction_supported(&self, emoji: &str) -> bool;

    fn image_dimensions(&self, bytes: &[u8]) -> Option<(u32, u32)>;

    fn rendered_text(&self, markdown: &str) -> String;

    /// Per name: the `@name` spans (in rendered text offsets) where a mention may sit.
    fn plain_mention_spans(
        &self,
        markdown: &str,
        names: &[String],
        ignore_case: bool,
    ) -> Vec<Vec<std::ops::Range<usize>>>;

    fn refresh_recent(&self, conversation_ids: Vec<String>) -> SourceFuture<'_, ()>;

    fn calendar(
        &self,
        _start: DateTime<Utc>,
        _end: DateTime<Utc>,
    ) -> SourceFuture<'_, Vec<Meeting>> {
        Box::pin(async { Err(SourceError::Unsupported("calendar")) })
    }

    fn transcript<'a>(&'a self, _meeting_chat_id: &'a str) -> SourceFuture<'a, Transcript> {
        Box::pin(async { Err(SourceError::Unsupported("transcript")) })
    }

    fn availability(
        &self,
        _emails: Vec<String>,
        _start: DateTime<Utc>,
        _end: DateTime<Utc>,
    ) -> SourceFuture<'_, Vec<PersonAvailability>> {
        Box::pin(async { Err(SourceError::Unsupported("availability")) })
    }

    fn create_meeting(&self, _draft: MeetingDraft) -> SourceFuture<'_, CreatedMeeting> {
        Box::pin(async { Err(SourceError::Unsupported("create_meeting")) })
    }

    fn mail_folders(&self) -> SourceFuture<'_, Vec<MailFolderInfo>> {
        Box::pin(async { Err(SourceError::Unsupported("mail")) })
    }

    fn list_mail(&self, _filter: MailFilter) -> SourceFuture<'_, Vec<MailItem>> {
        Box::pin(async { Err(SourceError::Unsupported("mail")) })
    }

    fn read_mail<'a>(&'a self, _message_id: &'a str) -> SourceFuture<'a, MailContent> {
        Box::pin(async { Err(SourceError::Unsupported("mail")) })
    }

    fn mark_mail_read<'a>(&'a self, _message_id: &'a str, _read: bool) -> SourceFuture<'a, ()> {
        Box::pin(async { Err(SourceError::Unsupported("mail")) })
    }

    fn send_mail(&self, _draft: MailDraft) -> SourceFuture<'_, MailSent> {
        Box::pin(async { Err(SourceError::Unsupported("mail")) })
    }

    fn reply_mail<'a>(
        &'a self,
        _message_id: &'a str,
        _comment: &'a str,
        _reply_all: bool,
    ) -> SourceFuture<'a, MailSent> {
        Box::pin(async { Err(SourceError::Unsupported("mail")) })
    }

    /// Returns the moved message's new id.
    fn move_mail<'a>(
        &'a self,
        _message_id: &'a str,
        _destination: &'a str,
    ) -> SourceFuture<'a, String> {
        Box::pin(async { Err(SourceError::Unsupported("mail")) })
    }

    fn calendar_events(
        &self,
        _start: DateTime<Utc>,
        _end: DateTime<Utc>,
        _limit: usize,
    ) -> SourceFuture<'_, Vec<CalendarEntry>> {
        Box::pin(async { Err(SourceError::Unsupported("calendar events")) })
    }

    fn calendar_event<'a>(&'a self, _event_id: &'a str) -> SourceFuture<'a, CalendarEntry> {
        Box::pin(async { Err(SourceError::Unsupported("calendar events")) })
    }

    fn create_event(&self, _event: NewCalendarEvent) -> SourceFuture<'_, CalendarEntry> {
        Box::pin(async { Err(SourceError::Unsupported("calendar events")) })
    }

    fn update_event<'a>(
        &'a self,
        _event_id: &'a str,
        _changes: CalendarEventChanges,
    ) -> SourceFuture<'a, CalendarEntry> {
        Box::pin(async { Err(SourceError::Unsupported("calendar events")) })
    }

    fn delete_event<'a>(&'a self, _event_id: &'a str) -> SourceFuture<'a, ()> {
        Box::pin(async { Err(SourceError::Unsupported("calendar events")) })
    }

    fn respond_event<'a>(
        &'a self,
        _event_id: &'a str,
        _response: EventResponse,
        _comment: Option<String>,
        _send_response: bool,
    ) -> SourceFuture<'a, ()> {
        Box::pin(async { Err(SourceError::Unsupported("calendar events")) })
    }
}
