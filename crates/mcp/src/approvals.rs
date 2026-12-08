//! The user's yes for an agent to use their mailbox or calendar: once, for a while, or always.
//!
//! A tool call asks, the app shows the request, the user answers. A time window and "always"
//! cover every later call of the same capability; "once" covers only the asked call. When the
//! agent stopped waiting before the user answered "once", the next identical call within the
//! request lifetime uses that answer.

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

fn request_key(capability: Capability, action: &str, details: &[String]) -> String {
    let mut key = format!("{}\n{action}", capability.key());
    for detail in details {
        key.push('\n');
        key.push_str(detail);
    }
    key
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

    /// Whether the call may go ahead now, or the ticket to wait on. Joins an identical open request.
    pub fn ask(
        &self,
        capability: Capability,
        agent: Option<String>,
        action: &str,
        details: Vec<String>,
        now: DateTime<Utc>,
    ) -> Ticket {
        if self.grant(capability, now).is_some() {
            return Ticket::Granted;
        }
        let key = request_key(capability, action, &details);
        let mut state = self.lock();
        expire(&mut state, now);
        if state.credits.remove(&key).is_some() {
            return Ticket::Granted;
        }
        if let Some(open) = state.pending.iter().find(|pending| pending.key == key) {
            return Ticket::Wait {
                request_id: open.request.id.clone(),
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
            key,
            answer: sender,
        });
        Ticket::Wait {
            request_id,
            answer: receiver,
        }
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
        if choice == ApprovalChoice::Once && pending.answer.receiver_count() == 0 {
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

    fn approvals() -> (Approvals, Arc<Store>) {
        let store = Arc::new(Store::open_in_memory().unwrap());
        (Approvals::new(store.clone()), store)
    }

    fn ask(approvals: &Approvals, capability: Capability, now: DateTime<Utc>) -> Ticket {
        approvals.ask(
            capability,
            Some("claude".to_owned()),
            "Send an email",
            vec!["To: bo@example.com".to_owned()],
            now,
        )
    }

    fn wait(ticket: Ticket) -> (String, watch::Receiver<Option<bool>>) {
        match ticket {
            Ticket::Wait { request_id, answer } => (request_id, answer),
            _ => panic!("expected a request"),
        }
    }

    #[test]
    fn once_allows_only_the_asked_call() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (id, answer) = wait(ask(&approvals, Capability::MailSend, now));
        assert!(approvals.answer(&id, ApprovalChoice::Once, now));
        assert_eq!(*answer.borrow(), Some(true));
        assert!(approvals.grant(Capability::MailSend, now).is_none());
        assert!(matches!(
            ask(&approvals, Capability::MailSend, now),
            Ticket::Wait { .. }
        ));
    }

    #[test]
    fn a_window_covers_later_calls_until_it_ends() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (id, _answer) = wait(ask(&approvals, Capability::MailRead, now));
        approvals.answer(&id, ApprovalChoice::TenMinutes, now);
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
        let (id, _answer) = wait(ask(&approvals, Capability::CalendarRead, now));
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
        let (id, answer) = wait(ask(&approvals, Capability::MailSend, now));
        assert!(approvals.answer(&id, ApprovalChoice::Deny, now));
        assert_eq!(*answer.borrow(), Some(false));
        assert!(approvals.grants(now).is_empty());
        assert!(!approvals.answer(&id, ApprovalChoice::Once, now));
    }

    #[test]
    fn an_identical_call_joins_the_open_request() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (first, _keep) = wait(ask(&approvals, Capability::MailSend, now));
        let (second, _) = wait(ask(&approvals, Capability::MailSend, now));
        assert_eq!(first, second);
        assert_eq!(approvals.pending(now).len(), 1);
    }

    #[test]
    fn a_late_once_is_kept_for_the_retried_call() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (id, answer) = wait(ask(&approvals, Capability::MailSend, now));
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
    fn unanswered_requests_expire() {
        let (approvals, _) = approvals();
        let now = Utc::now();
        let (_, answer) = wait(ask(&approvals, Capability::MailRead, now));
        let later = now + Duration::minutes(REQUEST_LIFETIME_MINUTES + 1);
        assert!(approvals.pending(later).is_empty());
        assert!(answer.has_changed().is_err());
    }
}
