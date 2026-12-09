use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chatsvc::{Attendee, Calendar, NewEvent, Repeat, Transcripts};
use chrono::{DateTime, Utc};
use mcp::{
    BusySlot, CalendarEntry, CalendarEventChanges, CreatedMeeting, EncodedImage, EventPerson,
    EventResponse, MailAttachmentInfo, MailContent, MailDraft, MailFilter, MailFolderInfo,
    MailItem, MailPerson, MailSent, Meeting, MeetingDraft, MessageExtras, NewCalendarEvent,
    PersonAvailability, SourceError, SourceFuture, TeamsSource, Transcript, TranscriptTurn,
};
use store::{MessageRecord, Store};
use teams_core::CoreEvent;

use super::extras::{image_kind, message_extras};
use super::image_scale::downscale;
use crate::backend::Engine;

const IMAGE_WAIT: Duration = Duration::from_secs(10);
const GUEST_ORG_NO_CALENDAR: &str = "the calendar is not available while a guest org is open";
const GUEST_ORG_NO_MAIL: &str = "the mailbox is not available while a guest org is open";

pub struct AppSource {
    store: Arc<Store>,
    engine: OnceLock<Arc<Engine>>,
}

impl AppSource {
    pub fn new(store: Arc<Store>) -> Self {
        AppSource {
            store,
            engine: OnceLock::new(),
        }
    }

    pub fn set_engine(&self, engine: Arc<Engine>) -> bool {
        self.engine.set(engine).is_ok()
    }

    fn engine(&self) -> Result<&Arc<Engine>, SourceError> {
        self.engine.get().ok_or(SourceError::NotConnected)
    }

    /// The Outlook calendar of the open org. A guest has no mailbox there, so a guest org has none.
    fn calendar_api(&self) -> Result<Calendar, SourceError> {
        let session = self.engine()?.remote().session();
        if session.tenant().is_some() {
            return Err(SourceError::Failed(GUEST_ORG_NO_CALENDAR.to_owned()));
        }
        Ok(Calendar::new(session))
    }

    /// Graph for the signed-in user's own mailbox and calendar; a guest org has neither.
    fn mailbox(&self, guest_error: &str) -> Result<&graph::Graph, SourceError> {
        let graph = self.engine()?.remote();
        if graph.session().tenant().is_some() {
            return Err(SourceError::Failed(guest_error.to_owned()));
        }
        Ok(graph)
    }
}

fn failed(error: impl std::fmt::Display) -> SourceError {
    SourceError::Failed(error.to_string())
}

fn mail_person(address: graph::MailAddress) -> MailPerson {
    MailPerson {
        name: address.name,
        address: address.address,
    }
}

fn mail_people(addresses: Vec<graph::MailAddress>) -> Vec<MailPerson> {
    addresses.into_iter().map(mail_person).collect()
}

fn mail_item(summary: graph::MailSummary) -> MailItem {
    MailItem {
        message_id: summary.id,
        conversation_id: summary.conversation_id,
        folder_id: summary.folder_id,
        subject: summary.subject,
        from: summary.from.map(mail_person),
        to: mail_people(summary.to),
        received_at: summary.received_at,
        preview: summary.preview,
        is_read: summary.is_read,
        has_attachments: summary.has_attachments,
        importance: summary.importance,
        flagged: summary.flagged,
    }
}

fn mail_content(message: graph::MailDetail) -> MailContent {
    MailContent {
        item: mail_item(message.summary),
        cc: mail_people(message.cc),
        bcc: mail_people(message.bcc),
        reply_to: mail_people(message.reply_to),
        sent_at: message.sent_at,
        body: message.body,
        web_link: message.web_link,
        attachments: message
            .attachments
            .into_iter()
            .map(|attachment| MailAttachmentInfo {
                name: attachment.name,
                size: attachment.size,
                content_type: attachment.content_type,
            })
            .collect(),
    }
}

/// The mailbox zone files an all-day event on the user's own dates; without it (the token
/// may lack the mailbox settings scope) the dates are UTC dates.
async fn all_day_zone(graph: &graph::Graph) -> Option<String> {
    match graph.mailbox_time_zone().await {
        Ok(zone) => zone,
        Err(error) => {
            log::debug!("agent api: mailbox time zone unavailable: {error}");
            None
        }
    }
}

fn saved_draft(draft: graph::SavedDraft) -> MailSent {
    MailSent::Draft {
        message_id: draft.id,
        web_link: draft.web_link,
    }
}

fn calendar_entry(event: graph::CalendarEvent) -> CalendarEntry {
    CalendarEntry {
        event_id: event.id,
        subject: event.subject,
        start: event.start,
        end: event.end,
        all_day: event.all_day,
        location: event.location,
        organizer: event.organizer.map(mail_person),
        attendees: event
            .attendees
            .into_iter()
            .map(|attendee| EventPerson {
                person: mail_person(attendee.person),
                kind: attendee.kind,
                response: attendee.response,
            })
            .collect(),
        preview: event.preview,
        body: event.body,
        online_meeting: event.online,
        join_url: event.join_url,
        show_as: event.show_as,
        my_response: event.my_response,
        is_organizer: event.is_organizer,
        cancelled: event.cancelled,
        series_master_id: event.series_master_id,
        web_link: event.web_link,
    }
}

impl TeamsSource for AppSource {
    fn store(&self) -> Result<Arc<Store>, SourceError> {
        Ok(self.store.clone())
    }

    fn me_id(&self) -> Option<String> {
        crate::data::me(&self.store).map(|person| person.user_id)
    }

    fn message_extras(&self, message: &MessageRecord, my_user_id: Option<&str>) -> MessageExtras {
        let mut extras = message_extras(message, my_user_id);
        let unnamed: Vec<String> = extras
            .forwarded
            .iter()
            .filter(|forward| forward.sender.is_none())
            .filter_map(|forward| forward.sender_id.clone())
            .collect();
        let names = crate::people::stored_names(&self.store, &unnamed);
        for forward in &mut extras.forwarded {
            if forward.sender.is_none() {
                forward.sender = forward
                    .sender_id
                    .as_ref()
                    .and_then(|sender_id| names.get(sender_id).cloned());
            }
        }
        extras
    }

    fn image_dimensions(&self, bytes: &[u8]) -> Option<(u32, u32)> {
        crate::inline_image::dimensions_of(bytes)
    }

    fn rendered_text(&self, markdown: &str) -> String {
        teams_core::Draft::from_markdown(markdown).text().to_owned()
    }

    fn plain_mention_spans(
        &self,
        markdown: &str,
        names: &[String],
        ignore_case: bool,
    ) -> Vec<Vec<std::ops::Range<usize>>> {
        let draft = teams_core::Draft::from_markdown(markdown);
        names
            .iter()
            .map(|name| teams_core::plain_mention_spans(&draft, name, ignore_case))
            .collect()
    }

    fn reaction_supported(&self, emoji: &str) -> bool {
        chatsvc::emotion_key(emoji).is_some()
    }

    fn image<'a>(
        &'a self,
        message: &'a MessageRecord,
        image_id: &'a str,
        max_edge: u32,
    ) -> SourceFuture<'a, EncodedImage> {
        Box::pin(async move {
            let engine = self.engine()?;
            let image = teams_core::images(message)
                .into_iter()
                .find(|image| image.id == image_id)
                .ok_or_else(|| SourceError::Failed(format!("unknown image_id {image_id}")))?;
            let mut events = engine.subscribe();
            if engine.image(image.key()).is_none() {
                engine.fetch_image(&image).await.map_err(|error| {
                    SourceError::Failed(format!("image could not be fetched: {error}"))
                })?;
            }
            let stored = match engine.image(image.key()) {
                Some(stored) => stored,
                None => {
                    wait_for_image(&mut events, image.key()).await;
                    if engine.image(image.key()).is_none() {
                        engine.fetch_image(&image).await.map_err(|error| {
                            SourceError::Failed(format!("image could not be fetched: {error}"))
                        })?;
                    }
                    engine.image(image.key()).ok_or_else(|| {
                        SourceError::Failed("the image is still loading, try again".to_owned())
                    })?
                }
            };
            let kind = image.kind();
            let scaled = tokio::task::spawn_blocking(move || downscale(&stored.bytes, max_edge))
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?
                .map_err(SourceError::Failed)?;
            Ok(EncodedImage {
                bytes: scaled.bytes,
                mime_type: scaled.mime_type.to_owned(),
                kind: image_kind(kind),
                alt: image.alt,
                width: scaled.width,
                height: scaled.height,
            })
        })
    }

    fn refresh_recent(&self, conversation_ids: Vec<String>) -> SourceFuture<'_, ()> {
        Box::pin(async move {
            let engine = self.engine()?;
            for conversation_id in conversation_ids {
                let _ = engine.fetch_newer(&conversation_id).await;
            }
            Ok(())
        })
    }

    fn calendar(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> SourceFuture<'_, Vec<Meeting>> {
        Box::pin(async move {
            let events = self
                .calendar_api()?
                .calendar_view(start, end)
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?;
            Ok(events
                .into_iter()
                .filter(|event| !event.cancelled)
                .map(|event| Meeting {
                    title: event.subject,
                    start: event.start,
                    end: event.end,
                    all_day: event.all_day,
                    organizer: event.organizer_name,
                    join_url: event.join_url,
                    meeting_chat_id: event.thread_id,
                })
                .collect())
        })
    }

    fn availability(
        &self,
        emails: Vec<String>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> SourceFuture<'_, Vec<PersonAvailability>> {
        Box::pin(async move {
            let schedules = self
                .calendar_api()?
                .schedules(&emails, start, end)
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?;
            Ok(schedules
                .into_iter()
                .map(|schedule| PersonAvailability {
                    email: schedule.email,
                    busy: schedule
                        .busy
                        .into_iter()
                        .map(|slot| BusySlot {
                            start: slot.start,
                            end: slot.end,
                            status: slot.status,
                        })
                        .collect(),
                    error: schedule.error,
                })
                .collect())
        })
    }

    fn create_meeting(&self, draft: MeetingDraft) -> SourceFuture<'_, CreatedMeeting> {
        Box::pin(async move {
            let calendar = self.calendar_api()?;
            let engine = self.engine()?;
            let mut names = Vec::with_capacity(draft.attendees.len());
            for address in &draft.attendees {
                let users = engine.search_people(address).await.unwrap_or_default();
                names.push(users.into_iter().find_map(|user| user.display_name));
            }
            let created = calendar
                .create_event(&new_event(draft, names))
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?;
            Ok(CreatedMeeting {
                join_url: created.join_url,
            })
        })
    }

    fn mail_folders(&self) -> SourceFuture<'_, Vec<MailFolderInfo>> {
        Box::pin(async move {
            let folders = self
                .mailbox(GUEST_ORG_NO_MAIL)?
                .mail_folders()
                .await
                .map_err(failed)?;
            Ok(folders
                .into_iter()
                .map(|folder| MailFolderInfo {
                    folder_id: folder.id,
                    name: folder.name,
                    unread: folder.unread,
                    total: folder.total,
                    child_folders: folder.child_folders,
                })
                .collect())
        })
    }

    fn list_mail(&self, filter: MailFilter) -> SourceFuture<'_, Vec<MailItem>> {
        Box::pin(async move {
            let query = graph::MailListQuery {
                folder: filter.folder,
                top: filter.limit,
                skip: filter.skip,
                unread_only: filter.unread_only,
                search: filter.search,
            };
            let messages = self
                .mailbox(GUEST_ORG_NO_MAIL)?
                .mail_messages(&query)
                .await
                .map_err(failed)?;
            Ok(messages.into_iter().map(mail_item).collect())
        })
    }

    fn read_mail<'a>(&'a self, message_id: &'a str) -> SourceFuture<'a, MailContent> {
        Box::pin(async move {
            let message = self
                .mailbox(GUEST_ORG_NO_MAIL)?
                .mail_detail(message_id)
                .await
                .map_err(failed)?;
            Ok(mail_content(message))
        })
    }

    fn mark_mail_read<'a>(&'a self, message_id: &'a str, read: bool) -> SourceFuture<'a, ()> {
        Box::pin(async move {
            self.mailbox(GUEST_ORG_NO_MAIL)?
                .set_mail_read_state(message_id, read)
                .await
                .map_err(failed)
        })
    }

    fn send_mail(&self, draft: MailDraft) -> SourceFuture<'_, MailSent> {
        Box::pin(async move {
            let mail = graph::NewMail {
                to: draft.to,
                cc: draft.cc,
                bcc: draft.bcc,
                subject: draft.subject,
                body: draft.body,
                html: draft.html,
            };
            let graph = self.mailbox(GUEST_ORG_NO_MAIL)?;
            match graph.send_mail(&mail).await {
                Ok(()) => Ok(MailSent::Sent),
                // The Teams sign-in has no Mail.Send: the user sends it from Outlook Drafts.
                Err(error) if error.is_not_granted() => graph
                    .save_mail_draft(&mail)
                    .await
                    .map(saved_draft)
                    .map_err(failed),
                Err(error) => Err(failed(error)),
            }
        })
    }

    fn reply_mail<'a>(
        &'a self,
        message_id: &'a str,
        comment: &'a str,
        reply_all: bool,
    ) -> SourceFuture<'a, MailSent> {
        Box::pin(async move {
            let graph = self.mailbox(GUEST_ORG_NO_MAIL)?;
            match graph.reply_mail(message_id, comment, reply_all).await {
                Ok(()) => Ok(MailSent::Sent),
                Err(error) if error.is_not_granted() => graph
                    .save_reply_draft(message_id, comment, reply_all)
                    .await
                    .map(saved_draft)
                    .map_err(failed),
                Err(error) => Err(failed(error)),
            }
        })
    }

    fn move_mail<'a>(
        &'a self,
        message_id: &'a str,
        destination: &'a str,
    ) -> SourceFuture<'a, String> {
        Box::pin(async move {
            self.mailbox(GUEST_ORG_NO_MAIL)?
                .move_mail(message_id, destination)
                .await
                .map_err(failed)
        })
    }

    fn calendar_events(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        limit: usize,
    ) -> SourceFuture<'_, Vec<CalendarEntry>> {
        Box::pin(async move {
            let events = self
                .mailbox(GUEST_ORG_NO_CALENDAR)?
                .calendar_events(start, end, limit)
                .await
                .map_err(failed)?;
            Ok(events.into_iter().map(calendar_entry).collect())
        })
    }

    fn calendar_event<'a>(&'a self, event_id: &'a str) -> SourceFuture<'a, CalendarEntry> {
        Box::pin(async move {
            let event = self
                .mailbox(GUEST_ORG_NO_CALENDAR)?
                .calendar_event(event_id)
                .await
                .map_err(failed)?;
            Ok(calendar_entry(event))
        })
    }

    fn create_event(&self, event: NewCalendarEvent) -> SourceFuture<'_, CalendarEntry> {
        Box::pin(async move {
            let graph = self.mailbox(GUEST_ORG_NO_CALENDAR)?;
            let time_zone = if event.all_day {
                all_day_zone(graph).await
            } else {
                None
            };
            let draft = graph::EventDraft {
                subject: event.subject,
                start: event.start,
                end: event.end,
                all_day: event.all_day,
                location: event.location,
                attendees: event.attendees,
                optional_attendees: event.optional_attendees,
                body: event.body,
                online_meeting: event.online_meeting,
                show_as: event.show_as,
                reminder_minutes: event.reminder_minutes,
                time_zone,
            };
            let created = graph.create_calendar_event(&draft).await.map_err(failed)?;
            Ok(calendar_entry(created))
        })
    }

    fn update_event<'a>(
        &'a self,
        event_id: &'a str,
        changes: CalendarEventChanges,
    ) -> SourceFuture<'a, CalendarEntry> {
        Box::pin(async move {
            let graph = self.mailbox(GUEST_ORG_NO_CALENDAR)?;
            let time_zone = if changes.all_day == Some(true) {
                all_day_zone(graph).await
            } else {
                None
            };
            let changes = graph::EventChanges {
                subject: changes.subject,
                start: changes.start,
                end: changes.end,
                all_day: changes.all_day,
                location: changes.location,
                attendees: changes.attendees.map(|attendees| {
                    attendees
                        .into_iter()
                        .map(|invitee| graph::EventInvitee {
                            address: invitee.address,
                            kind: invitee.kind,
                        })
                        .collect()
                }),
                body: changes.body,
                show_as: changes.show_as,
                time_zone,
            };
            let updated = graph
                .update_calendar_event(event_id, &changes)
                .await
                .map_err(failed)?;
            Ok(calendar_entry(updated))
        })
    }

    fn delete_event<'a>(&'a self, event_id: &'a str) -> SourceFuture<'a, ()> {
        Box::pin(async move {
            self.mailbox(GUEST_ORG_NO_CALENDAR)?
                .delete_calendar_event(event_id)
                .await
                .map_err(failed)
        })
    }

    fn respond_event<'a>(
        &'a self,
        event_id: &'a str,
        response: EventResponse,
        comment: Option<String>,
        send_response: bool,
    ) -> SourceFuture<'a, ()> {
        Box::pin(async move {
            let reply = match response {
                EventResponse::Accept => graph::EventReply::Accept,
                EventResponse::Tentative => graph::EventReply::Tentative,
                EventResponse::Decline => graph::EventReply::Decline,
            };
            self.mailbox(GUEST_ORG_NO_CALENDAR)?
                .respond_calendar_event(event_id, reply, comment.as_deref(), send_response)
                .await
                .map_err(failed)
        })
    }

    fn transcript<'a>(&'a self, meeting_chat_id: &'a str) -> SourceFuture<'a, Transcript> {
        Box::pin(async move {
            let engine = self.engine()?;
            let transcript = Transcripts::new(engine.remote().session())
                .for_meeting_chat(meeting_chat_id)
                .await
                .map_err(|error| SourceError::Failed(error.to_string()))?;
            Ok(Transcript {
                recording_name: transcript.recording_name,
                created_at: transcript.created_at,
                turns: transcript
                    .turns
                    .into_iter()
                    .map(|turn| TranscriptTurn {
                        speaker: turn.speaker,
                        start_seconds: turn.start_seconds,
                        end_seconds: turn.end_seconds,
                        text: turn.text,
                    })
                    .collect(),
            })
        })
    }
}

async fn wait_for_image(events: &mut tokio::sync::broadcast::Receiver<CoreEvent>, key: &str) {
    let _ = tokio::time::timeout(IMAGE_WAIT, async {
        loop {
            match events.recv().await {
                Ok(CoreEvent::ImagesChanged { keys }) if keys.iter().any(|known| known == key) => {
                    return;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use mcp::TeamsSource;
    use store::Store;

    use super::{AppSource, new_event};

    #[test]
    fn invitees_carry_their_name_or_fall_back_to_the_address() {
        let now = chrono::Utc::now();
        let draft = mcp::MeetingDraft {
            subject: "Sync".to_owned(),
            start: now,
            end: now,
            attendees: vec!["anna@example.com".to_owned(), "ext@example.org".to_owned()],
            description: String::new(),
        };
        let event = new_event(draft, vec![Some("Anna Berg".to_owned()), None]);
        let names: Vec<_> = event
            .attendees
            .iter()
            .map(|attendee| attendee.name.as_str())
            .collect();
        assert_eq!(names, ["Anna Berg", "ext@example.org"]);
    }

    fn source() -> AppSource {
        AppSource::new(Arc::new(Store::open_in_memory().unwrap()))
    }

    fn spans(markdown: &str, name: &str, ignore_case: bool) -> usize {
        source()
            .plain_mention_spans(markdown, &[name.to_owned()], ignore_case)
            .remove(0)
            .len()
    }

    #[test]
    fn mention_spans_follow_the_real_plain_text_rule() {
        assert_eq!(spans("**hi @Ada** and `@Bo`", "Ada", false), 1);
        assert_eq!(spans("**hi @Ada** and `@Bo`", "Bo", false), 0);
        assert_eq!(spans("@Ada hi", "Ada", false), 1);
        assert_eq!(spans("@ada hi", "Ada", true), 1);
        assert_eq!(spans("@ada hi", "Ada", false), 0);
        assert_eq!(spans("[x](https://e.com/@Ada) ops@Ada", "Ada", false), 0);
        let both = source().plain_mention_spans(
            "@Ada and @Bo",
            &["Ada".to_owned(), "Bo".to_owned()],
            false,
        );
        assert_eq!(both, [vec![0..4], vec![9..12]]);
    }

    #[test]
    fn the_other_trait_methods_do_real_work() {
        let source = source();
        assert_eq!(source.rendered_text("**bold** @Ada"), "bold @Ada");
        assert!(source.reaction_supported("\u{1F44D}"));
        assert!(!source.reaction_supported("not an emoji"));
        let mut png = Vec::new();
        image::RgbaImage::new(3, 2)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert_eq!(source.image_dimensions(&png), Some((3, 2)));
        assert_eq!(source.image_dimensions(b"nope"), None);
    }
}

fn new_event(draft: MeetingDraft, names: Vec<Option<String>>) -> NewEvent {
    NewEvent {
        subject: draft.subject,
        start: draft.start,
        end: draft.end,
        local_start: draft.start.naive_utc(),
        local_end: draft.end.naive_utc(),
        time_zone_name: None,
        attendees: draft
            .attendees
            .into_iter()
            .zip(names.into_iter().chain(std::iter::repeat(None)))
            .map(|(address, name)| Attendee {
                name: name.unwrap_or_else(|| address.clone()),
                address,
            })
            .collect(),
        repeat: Repeat::Never,
        details: draft.description,
    }
}
