//! Outlook calendar events of the signed-in user (`/me/calendarView`, `/me/events`).
//!
//! Only used by the MCP agent tools; the calendar view reads through the Teams middle tier.

use chrono::{DateTime, Duration, NaiveDateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use session::{GRAPH, Method, Request, Scope};

use crate::client::Graph;
use crate::error::{Error, Result};
use crate::outlook_mail::{MailAddress, address, items, text};
use crate::urls::segment;

const SCOPE: &str = "Calendars.ReadWrite";
/// `MailboxSettings.Read` is not granted to the Teams web app; `ReadWrite` is (see `mailbox.rs`).
const SETTINGS_SCOPE: &str = "MailboxSettings.ReadWrite";
const EVENT_FIELDS: &str = "id,subject,start,end,isAllDay,location,organizer,attendees,\
bodyPreview,isOnlineMeeting,onlineMeeting,showAs,responseStatus,isOrganizer,isCancelled,\
seriesMasterId,type,webLink";
const GRAPH_TIME: &str = "%Y-%m-%dT%H:%M:%S%.f";
/// Times come back in UTC instead of the event's own Windows time zone.
const PREFER_UTC: &str = "outlook.timezone=\"UTC\"";
const PREFER_TEXT: &str = "outlook.body-content-type=\"text\"";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventAttendee {
    pub person: MailAddress,
    /// `required`, `optional` or `resource`.
    pub kind: Option<String>,
    /// `none`, `accepted`, `tentativelyAccepted`, `declined`, `notResponded`, `organizer`.
    pub response: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarEvent {
    pub id: String,
    pub subject: String,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub all_day: bool,
    pub location: Option<String>,
    pub organizer: Option<MailAddress>,
    pub attendees: Vec<EventAttendee>,
    pub preview: String,
    pub body: Option<String>,
    pub online: bool,
    pub join_url: Option<String>,
    pub show_as: Option<String>,
    pub my_response: Option<String>,
    pub is_organizer: bool,
    pub cancelled: bool,
    pub series_master_id: Option<String>,
    pub kind: Option<String>,
    pub web_link: Option<String>,
}

/// An attendee to set on an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventInvitee {
    pub address: String,
    /// `required`, `optional` or `resource`.
    pub kind: String,
}

/// All-day dates are midnight UTC of the day; `time_zone` (the mailbox's, Windows or IANA name)
/// is the zone Outlook files them in. Timed events are always sent in UTC.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventDraft {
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
    pub time_zone: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventChanges {
    pub subject: Option<String>,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub all_day: Option<bool>,
    pub location: Option<String>,
    /// The complete new list; Graph replaces the old one.
    pub attendees: Option<Vec<EventInvitee>>,
    pub body: Option<String>,
    pub show_as: Option<String>,
    /// As in `EventDraft`. Start, end and all_day are sent together.
    pub time_zone: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventReply {
    Accept,
    Tentative,
    Decline,
}

impl EventReply {
    fn action(self) -> &'static str {
        match self {
            EventReply::Accept => "accept",
            EventReply::Tentative => "tentativelyAccept",
            EventReply::Decline => "decline",
        }
    }
}

impl Graph {
    pub async fn calendar_events(
        &self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        top: usize,
    ) -> Result<Vec<CalendarEvent>> {
        let url = calendar_view_url(start, end, top);
        let body = self.send_prefer(Request::get(url), PREFER_UTC).await?;
        Ok(items(&body).iter().filter_map(parse_event).collect())
    }

    pub async fn calendar_event(&self, event_id: &str) -> Result<CalendarEvent> {
        let url = format!(
            "{GRAPH}/v1.0/me/events/{}?$select={EVENT_FIELDS},body",
            segment(event_id)
        );
        let body = self
            .send_prefer(
                Request::get(url.clone()),
                &format!("{PREFER_UTC}, {PREFER_TEXT}"),
            )
            .await?;
        parse_event(&body).ok_or_else(|| Error::from(session::Error::api(200, &url, body.clone())))
    }

    pub async fn create_calendar_event(&self, draft: &EventDraft) -> Result<CalendarEvent> {
        let url = format!("{GRAPH}/v1.0/me/events");
        let request = Request {
            method: Method::Post,
            body: Some(event_body(draft)),
            ..Request::get(url.clone())
        };
        let body = self.send_prefer(request, PREFER_UTC).await?;
        parse_event(&body).ok_or_else(|| Error::from(session::Error::api(200, &url, body.clone())))
    }

    pub async fn update_calendar_event(
        &self,
        event_id: &str,
        changes: &EventChanges,
    ) -> Result<CalendarEvent> {
        let url = format!("{GRAPH}/v1.0/me/events/{}", segment(event_id));
        let request = Request {
            method: Method::Patch,
            body: Some(changes_body(changes)),
            ..Request::get(url.clone())
        };
        let body = self.send_prefer(request, PREFER_UTC).await?;
        parse_event(&body).ok_or_else(|| Error::from(session::Error::api(200, &url, body.clone())))
    }

    /// For a meeting the user organizes, Outlook sends the attendees a cancellation.
    pub async fn delete_calendar_event(&self, event_id: &str) -> Result<()> {
        self.session()
            .request(
                Method::Delete,
                &format!("{GRAPH}/v1.0/me/events/{}", segment(event_id)),
                &Scope::graph(SCOPE),
                None,
            )
            .await?;
        Ok(())
    }

    pub async fn respond_calendar_event(
        &self,
        event_id: &str,
        reply: EventReply,
        comment: Option<&str>,
        send_response: bool,
    ) -> Result<()> {
        let mut body = json!({ "sendResponse": send_response });
        if let Some(comment) = comment.filter(|comment| !comment.trim().is_empty()) {
            body["comment"] = json!(comment);
        }
        self.session()
            .request(
                Method::Post,
                &format!(
                    "{GRAPH}/v1.0/me/events/{}/{}",
                    segment(event_id),
                    reply.action()
                ),
                &Scope::graph(SCOPE),
                Some(body),
            )
            .await?;
        Ok(())
    }

    /// The mailbox time zone (`/me/mailboxSettings`), for all-day events.
    pub async fn mailbox_time_zone(&self) -> Result<Option<String>> {
        let body = self
            .get(
                &format!("{GRAPH}/v1.0/me/mailboxSettings/timeZone"),
                &Scope::graph(SETTINGS_SCOPE),
            )
            .await?;
        Ok(text(&body, "value").filter(|zone| !zone.trim().is_empty()))
    }

    async fn send_prefer(&self, mut request: Request, prefer: &str) -> Result<Value> {
        request
            .headers
            .push(("Prefer".to_owned(), prefer.to_owned()));
        Ok(self
            .session()
            .send(request, &Scope::graph(SCOPE))
            .await?
            .body)
    }
}

fn graph_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn calendar_view_url(start: DateTime<Utc>, end: DateTime<Utc>, top: usize) -> String {
    format!(
        "{GRAPH}/v1.0/me/calendarView?startDateTime={}&endDateTime={}&$top={}&$orderby={}&$select={EVENT_FIELDS}",
        segment(&graph_time(start)),
        segment(&graph_time(end)),
        top.max(1),
        segment("start/dateTime"),
    )
}

fn date_time(time: DateTime<Utc>, all_day: bool, time_zone: Option<&str>) -> Value {
    if all_day {
        json!({
            "dateTime": time.format("%Y-%m-%dT00:00:00").to_string(),
            "timeZone": time_zone.unwrap_or("UTC"),
        })
    } else {
        json!({ "dateTime": time.format("%Y-%m-%dT%H:%M:%S").to_string(), "timeZone": "UTC" })
    }
}

fn attendee(address: &str, kind: &str) -> Value {
    json!({ "emailAddress": { "address": address }, "type": kind })
}

fn attendee_list(required: &[String], optional: &[String]) -> Vec<Value> {
    required
        .iter()
        .map(|address| attendee(address, "required"))
        .chain(optional.iter().map(|address| attendee(address, "optional")))
        .collect()
}

pub fn event_body(draft: &EventDraft) -> Value {
    let mut body = json!({
        "subject": draft.subject,
        "body": { "contentType": "Text", "content": draft.body },
        "start": date_time(draft.start, draft.all_day, draft.time_zone.as_deref()),
        "end": date_time(draft.end, draft.all_day, draft.time_zone.as_deref()),
        "isAllDay": draft.all_day,
        "attendees": attendee_list(&draft.attendees, &draft.optional_attendees),
    });
    if let Some(location) = &draft.location {
        body["location"] = json!({ "displayName": location });
    }
    if draft.online_meeting {
        body["isOnlineMeeting"] = json!(true);
        body["onlineMeetingProvider"] = json!("teamsForBusiness");
    }
    if let Some(show_as) = &draft.show_as {
        body["showAs"] = json!(show_as);
    }
    if let Some(minutes) = draft.reminder_minutes {
        body["isReminderOn"] = json!(true);
        body["reminderMinutesBeforeStart"] = json!(minutes);
    }
    body
}

pub fn changes_body(changes: &EventChanges) -> Value {
    let mut body = Map::new();
    let all_day = changes.all_day.unwrap_or(false);
    let zone = changes.time_zone.as_deref();
    if let Some(subject) = &changes.subject {
        body.insert("subject".into(), json!(subject));
    }
    if let Some(start) = changes.start {
        body.insert("start".into(), date_time(start, all_day, zone));
    }
    if let Some(end) = changes.end {
        body.insert("end".into(), date_time(end, all_day, zone));
    }
    if let Some(all_day) = changes.all_day {
        body.insert("isAllDay".into(), json!(all_day));
    }
    if let Some(location) = &changes.location {
        body.insert("location".into(), json!({ "displayName": location }));
    }
    if let Some(attendees) = &changes.attendees {
        let list: Vec<Value> = attendees
            .iter()
            .map(|invitee| attendee(&invitee.address, &invitee.kind))
            .collect();
        body.insert("attendees".into(), json!(list));
    }
    if let Some(text) = &changes.body {
        body.insert(
            "body".into(),
            json!({ "contentType": "Text", "content": text }),
        );
    }
    if let Some(show_as) = &changes.show_as {
        body.insert("showAs".into(), json!(show_as));
    }
    Value::Object(body)
}

fn utc_time(value: &Value) -> Option<DateTime<Utc>> {
    let text = value.get("dateTime")?.as_str()?;
    let zone = value
        .get("timeZone")
        .and_then(Value::as_str)
        .unwrap_or("UTC");
    if !zone.eq_ignore_ascii_case("UTC") {
        return None;
    }
    NaiveDateTime::parse_from_str(text, GRAPH_TIME)
        .ok()
        .map(|time| time.and_utc())
}

/// An all-day event read in UTC starts at midnight of the mailbox zone, e.g. 23:00 the day
/// before for UTC+1: the nearest midnight is its date.
fn nearest_midnight(time: DateTime<Utc>) -> DateTime<Utc> {
    (time + Duration::hours(12))
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .map_or(time, |midnight| midnight.and_utc())
}

pub fn parse_event(value: &Value) -> Option<CalendarEvent> {
    let all_day = value
        .get("isAllDay")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let day = |time: DateTime<Utc>| {
        if all_day {
            nearest_midnight(time)
        } else {
            time
        }
    };
    Some(CalendarEvent {
        id: text(value, "id")?,
        subject: text(value, "subject").unwrap_or_default(),
        start: day(utc_time(value.get("start")?)?),
        end: day(utc_time(value.get("end")?)?),
        all_day,
        location: value
            .pointer("/location/displayName")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned),
        organizer: value.get("organizer").and_then(address),
        attendees: value
            .get("attendees")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|attendee| {
                        Some(EventAttendee {
                            person: address(attendee)?,
                            kind: text(attendee, "type"),
                            response: attendee
                                .pointer("/status/response")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default(),
        preview: text(value, "bodyPreview").unwrap_or_default(),
        body: value
            .pointer("/body/content")
            .and_then(Value::as_str)
            .map(str::to_owned),
        online: value
            .get("isOnlineMeeting")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        join_url: value
            .pointer("/onlineMeeting/joinUrl")
            .and_then(Value::as_str)
            .map(str::to_owned),
        show_as: text(value, "showAs"),
        my_response: value
            .pointer("/responseStatus/response")
            .and_then(Value::as_str)
            .map(str::to_owned),
        is_organizer: value
            .get("isOrganizer")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        cancelled: value
            .get("isCancelled")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        series_master_id: text(value, "seriesMasterId"),
        kind: text(value, "type"),
        web_link: text(value, "webLink"),
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn event() -> Value {
        // Shape of GET /me/events/{id} with Prefer outlook.timezone="UTC", Graph v1.0 reference, demo values.
        json!({
            "id": "AAMkEv=",
            "subject": "Release review",
            "start": {"dateTime": "2026-11-20T09:00:00.0000000", "timeZone": "UTC"},
            "end": {"dateTime": "2026-11-20T10:00:00.0000000", "timeZone": "UTC"},
            "isAllDay": false,
            "location": {"displayName": "Room 4"},
            "organizer": {"emailAddress": {"name": "Ada Example", "address": "ada@example.com"}},
            "attendees": [{
                "type": "required",
                "status": {"response": "accepted", "time": "2026-11-19T08:00:00Z"},
                "emailAddress": {"name": "Bo", "address": "bo@example.com"}
            }],
            "bodyPreview": "Agenda",
            "body": {"contentType": "text", "content": "Agenda\n1. Plan"},
            "isOnlineMeeting": true,
            "onlineMeeting": {"joinUrl": "https://teams.microsoft.com/l/meetup-join/x"},
            "showAs": "busy",
            "responseStatus": {"response": "organizer"},
            "isOrganizer": true,
            "isCancelled": false,
            "type": "singleInstance"
        })
    }

    #[test]
    fn an_event_parses_in_utc_with_attendees() {
        let parsed = parse_event(&event()).unwrap();
        assert_eq!(
            parsed.start,
            Utc.with_ymd_and_hms(2026, 11, 20, 9, 0, 0).unwrap()
        );
        assert_eq!(parsed.location.as_deref(), Some("Room 4"));
        assert_eq!(parsed.attendees[0].response.as_deref(), Some("accepted"));
        assert_eq!(parsed.attendees[0].person.address, "bo@example.com");
        assert_eq!(parsed.body.as_deref(), Some("Agenda\n1. Plan"));
        assert!(parsed.is_organizer && parsed.online);
    }

    #[test]
    fn an_event_in_another_zone_is_not_misread_as_utc() {
        let mut value = event();
        value["start"]["timeZone"] = json!("W. Europe Standard Time");
        assert!(parse_event(&value).is_none());
    }

    #[test]
    fn a_draft_becomes_a_graph_event() {
        let start = Utc.with_ymd_and_hms(2026, 11, 20, 9, 30, 0).unwrap();
        let body = event_body(&EventDraft {
            subject: "Sync".to_owned(),
            start,
            end: start + chrono::Duration::minutes(30),
            attendees: vec!["bo@example.com".to_owned()],
            optional_attendees: vec!["cy@example.com".to_owned()],
            location: Some("Room 4".to_owned()),
            online_meeting: true,
            ..EventDraft::default()
        });
        assert_eq!(
            body["start"],
            json!({"dateTime": "2026-11-20T09:30:00", "timeZone": "UTC"})
        );
        assert_eq!(body["attendees"][1]["type"], "optional");
        assert_eq!(body["onlineMeetingProvider"], "teamsForBusiness");
        assert_eq!(body["location"]["displayName"], "Room 4");
        assert!(body.get("showAs").is_none());
    }

    #[test]
    fn all_day_dates_keep_their_day() {
        let mut value = event();
        value["isAllDay"] = json!(true);
        value["start"]["dateTime"] = json!("2026-11-19T23:00:00.0000000");
        value["end"]["dateTime"] = json!("2026-11-20T23:00:00.0000000");
        let parsed = parse_event(&value).unwrap();
        assert_eq!(
            (parsed.start, parsed.end),
            (
                Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap(),
                Utc.with_ymd_and_hms(2026, 11, 21, 0, 0, 0).unwrap()
            )
        );
        value["start"]["dateTime"] = json!("2026-11-20T05:00:00.0000000");
        assert_eq!(
            parse_event(&value).unwrap().start,
            Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap()
        );
        let day = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
        let body = changes_body(&EventChanges {
            start: Some(day),
            end: Some(day + chrono::Duration::days(1)),
            all_day: Some(true),
            attendees: Some(vec![EventInvitee {
                address: "room@example.com".to_owned(),
                kind: "resource".to_owned(),
            }]),
            time_zone: Some("W. Europe Standard Time".to_owned()),
            ..EventChanges::default()
        });
        assert_eq!(
            body["end"],
            json!({"dateTime": "2026-11-21T00:00:00", "timeZone": "W. Europe Standard Time"})
        );
        assert_eq!(body["attendees"][0]["type"], "resource");
    }

    #[test]
    fn changes_only_carry_what_changed() {
        let body = changes_body(&EventChanges {
            subject: Some("New title".to_owned()),
            ..EventChanges::default()
        });
        assert_eq!(body, json!({"subject": "New title"}));
    }

    #[test]
    fn the_calendar_view_url_encodes_the_window() {
        let start = Utc.with_ymd_and_hms(2026, 11, 20, 0, 0, 0).unwrap();
        let url = calendar_view_url(start, start + chrono::Duration::days(1), 50);
        assert!(url.contains("startDateTime=2026-11-20T00%3A00%3A00Z"));
        assert!(url.contains("$orderby=start%2FdateTime"));
    }
}
