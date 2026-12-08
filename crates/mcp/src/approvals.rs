//! The user's yes for an agent to use their mailbox or calendar: once, for a while, or always.
//!
//! A tool call asks, the app shows the request, the user answers. A time window and "always"
//! cover every later call of the same capability, from any agent connected with the token: the
//! agent name is what the caller claims. "Once" covers exactly one call with exactly the asked
//! content (the caller's fingerprint of the full payload): identical calls waiting together
//! share the request, but only the first to claim the answer goes ahead, and a call retried
//! after the agent stopped waiting can still claim it within the request lifetime.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use store::Store;
use tokio::sync::watch;

const ALWAYS_KEY: &str = "mcp.approvals.always";
/// How long an unanswered request stays open, and how long a late "once" waits for its call.
pub const REQUEST_LIFETIME_MINUTES: i64 = 10;
const MAX_PENDING: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    MailRead,
    MailOrganize,
    MailSend,
    CalendarRead,
    CalendarWrite,
}

impl Capability {
    pub const ALL: [Capability; 5] = [
        Capability::MailRead,
        Capability::MailOrganize,
        Capability::MailSend,
        Capability::CalendarRead,
        Capability::CalendarWrite,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Capability::MailRead => "mail_read",
            Capability::MailOrganize => "mail_organize",
            Capability::MailSend => "mail_send",
            Capability::CalendarRead => "calendar_read",
            Capability::CalendarWrite => "calendar_write",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Capability::ALL
            .into_iter()
            .find(|capability| capability.key() == key)
    }

    /// Completes "<Agent> wants to ...".
    pub fn label(self) -> &'static str {
        match self {
            Capability::MailRead => "read your email",
            Capability::MailOrganize => "move and mark your email",
            Capability::MailSend => "send email as you",
            Capability::CalendarRead => "read your calendar",
            Capability::CalendarWrite => "change your calendar",
        }
    }

    /// Whether other people see the result: mail goes out, invitations and cancellations are sent.
    pub fn reaches_others(self) -> bool {
        matches!(self, Capability::MailSend | Capability::CalendarWrite)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalChoice {
    Once,
    TenMinutes,
    OneHour,
    Always,
    Deny,
}

impl ApprovalChoice {
    fn window(self) -> Option<Duration> {
        match self {
            ApprovalChoice::TenMinutes => Some(Duration::minutes(10)),
            ApprovalChoice::OneHour => Some(Duration::hours(1)),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: String,
    pub capability: Capability,
    pub agent: Option<String>,
    /// One line, for example "Send an email".
    pub action: String,
    /// What exactly: recipients, subject, folder, time window.
    pub details: Vec<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grant {
    Until(DateTime<Utc>),
    Always,
}

pub enum Ticket {
    Granted,
    /// The answer arrives as `Some(true)` (allowed) or `Some(false)` (declined).
    Wait {
        request_id: String,
        /// Pass to `claim` once the answer is `Some(true)`.
        key: String,
        answer: watch::Receiver<Option<bool>>,
    },
    TooMany,
}

struct Pending {
    request: ApprovalRequest,
    key: String,
    answer: watch::Sender<Option<bool>>,
}

#[derive(Default)]
struct State {
    windows: HashMap<Capability, DateTime<Utc>>,
    always: BTreeSet<Capability>,
    pending: Vec<Pending>,
    credits: HashMap<String, DateTime<Utc>>,
}

pub struct Approvals {
    state: Mutex<State>,
    store: Arc<Store>,
}

fn request_key(capability: Capability, fingerprint: &str) -> String {
    format!("{}\n{fingerprint}", capability.key())
}

fn parse_always(text: &str) -> BTreeSet<Capability> {
    text.split(',').filter_map(Capability::from_key).collect()
}

fn serialize_always(always: &BTreeSet<Capability>) -> String {
    always
        .iter()
        .map(|capability| capability.key())
        .collect::<Vec<_>>()
        .join(",")
}

impl Approvals {
    pub fn new(store: Arc<Store>) -> Self {
        let always = store
            .meta(ALWAYS_KEY)
            .ok()
            .flatten()
            .map(|text| parse_always(&text))
            .unwrap_or_default();
        Approvals {
            state: Mutex::new(State {
                always,
                ..State::default()
            }),
            store,
        }
    }

    pub fn grant(&self, capability: Capability, now: DateTime<Utc>) -> Option<Grant> {
        let state = self.lock();
        if state.always.contains(&capability) {
            return Some(Grant::Always);
        }
        state
            .windows
            .get(&capability)
            .filter(|until| **until > now)
            .map(|until| Grant::Until(*until))
    }

    pub fn grants(&self, now: DateTime<Utc>) -> Vec<(Capability, Grant)> {
        Capability::ALL
            .into_iter()
            .filter_map(|capability| Some((capability, self.grant(capability, now)?)))
            .collect()
    }

    /// Whether the call may go ahead now, or the ticket to wait on. Joins an open request with
    /// the same fingerprint, which must cover everything the call would do.
    pub fn ask(
        &self,
        capability: Capability,
        agent: Option<String>,
        action: &str,
        details: Vec<String>,
        fingerprint: &str,
        now: DateTime<Utc>,
    ) -> Ticket {
        if self.grant(capability, now).is_some() {
            return Ticket::Granted;
        }
        let key = request_key(capability, fingerprint);
        let mut state = self.lock();
        expire(&mut state, now);
        if state.credits.remove(&key).is_some() {
            return Ticket::Granted;
        }
        if let Some(open) = state.pending.iter().find(|pending| pending.key == key) {
            return Ticket::Wait {
                request_id: open.request.id.clone(),
                key,
                answer: open.answer.subscribe(),
            };
        }
        if state.pending.len() >= MAX_PENDING {
            return Ticket::TooMany;
        }
        let (sender, receiver) = watch::channel(None);
        let request = ApprovalRequest {
            id: uuid::Uuid::new_v4().to_string(),
            capability,
            agent,
            action: action.to_owned(),
            details,
            created_at: now,
        };
        let request_id = request.id.clone();
        state.pending.push(Pending {
            request,
            key: key.clone(),
            answer: sender,
        });
        Ticket::Wait {
            request_id,
            key,
            answer: receiver,
        }
    }

    /// After an allowed answer: whether this caller may go ahead. A "once" is used up by the
    /// first claim; a time window or "always" lets every caller through.
    pub fn claim(&self, capability: Capability, key: &str, now: DateTime<Utc>) -> bool {
        if self.grant(capability, now).is_some() {
            return true;
        }
        let mut state = self.lock();
        expire(&mut state, now);
        state.credits.remove(key).is_some()
    }

    /// Applies the user's answer. False when the request is gone (answered or expired).
    pub fn answer(&self, request_id: &str, choice: ApprovalChoice, now: DateTime<Utc>) -> bool {
        let mut state = self.lock();
        expire(&mut state, now);
        let Some(index) = state
            .pending
            .iter()
            .position(|pending| pending.request.id == request_id)
        else {
            return false;
        };
        let pending = state.pending.remove(index);
        let capability = pending.request.capability;
        let allowed = choice != ApprovalChoice::Deny;
        if let Some(window) = choice.window() {
            state.windows.insert(capability, now + window);
        }
        if choice == ApprovalChoice::Always {
            state.always.insert(capability);
            let _ = self
                .store
                .set_meta(ALWAYS_KEY, &serialize_always(&state.always));
        }
        if choice == ApprovalChoice::Once {
            state.credits.insert(
                pending.key.clone(),
                now + Duration::minutes(REQUEST_LIFETIME_MINUTES),
            );
        }
        let _ = pending.answer.send(Some(allowed));
        true
    }

    pub fn revoke(&self, capability: Capability) {
        let mut state = self.lock();
        state.windows.remove(&capability);
        if state.always.remove(&capability) {
            let _ = self
                .store
                .set_meta(ALWAYS_KEY, &serialize_always(&state.always));
        }
    }

    pub fn pending(&self, now: DateTime<Utc>) -> Vec<ApprovalRequest> {
        let mut state = self.lock();
        expire(&mut state, now);
        state
            .pending
            .iter()
            .map(|pending| pending.request.clone())
            .collect()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Dropping the sender ends every wait on an expired request.
fn expire(state: &mut State, now: DateTime<Utc>) {
    let lifetime = Duration::minutes(REQUEST_LIFETIME_MINUTES);
    state
        .pending
        .retain(|pending| now - pending.request.created_at < lifetime);
    state.credits.retain(|_, until| *until > now);
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEND: &str = "{\"to\":[\"bo@example.com\"],\"body\":\"Hi\"}";

    fn approvals() -> (Approvals, Arc<Store>) {
        let store = Arc::new(Store::open_in_memory().unwrap());
        (Approvals::new(store.clone()), store)
    }

    fn ask_with(
        approvals: &Approvals,
        capability: Capability,
        fingerprint: &str,
        now: DateTime<Utc>,
    ) -> Ticket {
        approvals.ask(
            capability,
            Some("claude".to_owned()),
            "Send an email",
            vec!["To: bo@example.com".to_owned()],
            fingerprint,
            now,
        )
    }

    fn ask(approvals: &Approvals, capability: Capability, now: DateTime<Utc>) -> Ticket {
        ask_with(approvals, capability, SEND, now)
    }

    fn wait(ticket: Ticket) -> (String, String, watch::Receiver<Option<bool>>) {
        match ticket {
            Ticket::Wait {
                request_id,
                key,
                answer,
            } => (request_id, key, answer),
            _ => panic!("expected a request"),
        }
    }

    #[test]
    fn once_allows_exactly_one_call() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (id, key, answer) = wait(ask(&approvals, Capability::MailSend, now));
        let (_, _, joined) = wait(ask(&approvals, Capability::MailSend, now));
        assert!(approvals.answer(&id, ApprovalChoice::Once, now));
        assert_eq!(*answer.borrow(), Some(true));
        assert_eq!(*joined.borrow(), Some(true));
        assert!(approvals.claim(Capability::MailSend, &key, now));
        assert!(!approvals.claim(Capability::MailSend, &key, now));
        assert!(approvals.grant(Capability::MailSend, now).is_none());
        assert!(matches!(
            ask(&approvals, Capability::MailSend, now),
            Ticket::Wait { .. }
        ));
    }

    #[test]
    fn a_different_payload_is_a_different_request() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (first, _, _keep) = wait(ask(&approvals, Capability::MailSend, now));
        let (second, _, _) = wait(ask_with(
            &approvals,
            Capability::MailSend,
            "{\"to\":[\"bo@example.com\"],\"body\":\"Hi, and more\"}",
            now,
        ));
        assert_ne!(first, second);
        assert_eq!(approvals.pending(now).len(), 2);
    }

    #[test]
    fn a_window_covers_later_calls_until_it_ends() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (id, key, _answer) = wait(ask(&approvals, Capability::MailRead, now));
        approvals.answer(&id, ApprovalChoice::TenMinutes, now);
        assert!(approvals.claim(Capability::MailRead, &key, now));
        assert!(approvals.claim(Capability::MailRead, &key, now));
        assert!(matches!(
            ask(&approvals, Capability::MailRead, now + Duration::minutes(9)),
            Ticket::Granted
        ));
        assert!(matches!(
            ask(&approvals, Capability::MailSend, now),
            Ticket::Wait { .. }
        ));
        assert!(matches!(
            ask(
                &approvals,
                Capability::MailRead,
                now + Duration::minutes(11)
            ),
            Ticket::Wait { .. }
        ));
    }

    #[test]
    fn always_survives_a_restart_until_revoked() {
        let (approvals, store) = approvals();
        let now = Utc::now();
        let (id, _, _answer) = wait(ask(&approvals, Capability::CalendarRead, now));
        approvals.answer(&id, ApprovalChoice::Always, now);
        let restarted = Approvals::new(store.clone());
        assert_eq!(
            restarted.grant(Capability::CalendarRead, now + Duration::days(400)),
            Some(Grant::Always)
        );
        restarted.revoke(Capability::CalendarRead);
        assert!(
            Approvals::new(store)
                .grant(Capability::CalendarRead, now)
                .is_none()
        );
    }

    #[test]
    fn deny_answers_false_and_grants_nothing() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (id, key, answer) = wait(ask(&approvals, Capability::MailSend, now));
        assert!(approvals.answer(&id, ApprovalChoice::Deny, now));
        assert_eq!(*answer.borrow(), Some(false));
        assert!(approvals.grants(now).is_empty());
        assert!(!approvals.claim(Capability::MailSend, &key, now));
        assert!(!approvals.answer(&id, ApprovalChoice::Once, now));
    }

    #[test]
    fn a_late_once_is_kept_for_the_retried_call() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (id, _, answer) = wait(ask(&approvals, Capability::MailSend, now));
        drop(answer);
        approvals.answer(&id, ApprovalChoice::Once, now);
        assert!(matches!(
            ask(&approvals, Capability::MailSend, now),
            Ticket::Granted
        ));
        assert!(matches!(
            ask(&approvals, Capability::MailSend, now),
            Ticket::Wait { .. }
        ));
    }

    #[test]
    fn unanswered_requests_and_unused_answers_expire() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (_, _, answer) = wait(ask(&approvals, Capability::MailRead, now));
        let later = now + Duration::minutes(REQUEST_LIFETIME_MINUTES + 1);
        assert!(approvals.pending(later).is_empty());
        assert!(answer.has_changed().is_err());
        let (id, key, _answer) = wait(ask(&approvals, Capability::MailSend, later));
        approvals.answer(&id, ApprovalChoice::Once, later);
        let much_later = later + Duration::minutes(REQUEST_LIFETIME_MINUTES + 1);
        assert!(!approvals.claim(Capability::MailSend, &key, much_later));
    }
}
