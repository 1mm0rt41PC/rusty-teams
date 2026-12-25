use std::collections::HashSet;
use std::time::Duration;

use app_base::ui_locale::{tr, tr_with};
use gpui_kit::*;
use mcp::{MailAction, MailOutcome, MailProposal, TeamsSource};

use super::handle;
use crate::app_state::AppHandle;
use crate::notice::NoticeAction;
use crate::settings_section::SettingsSection;

/// How long a mail-read approval lasts before the agent must ask again.
const READ_GRANT: Duration = Duration::from_secs(600);

pub fn unannounced<'a>(
    announced: &HashSet<String>,
    pending: &'a [MailProposal],
) -> Vec<&'a MailProposal> {
    pending
        .iter()
        .filter(|proposal| !announced.contains(&proposal.id))
        .collect()
}

pub fn announce(proposal: &MailProposal, cx: &mut App) {
    let Some(handle) = cx.try_global::<AppHandle>() else {
        return;
    };
    let text = tr_with(
        "agent_api.proposes_mail",
        &[
            ("agent", super::agent_label(proposal.agent.as_deref())),
            ("summary", proposal.action.summary().as_str()),
        ],
    );
    let action = NoticeAction::new(&tr("agents.toast.review"), |state, cx| {
        state.open_settings(SettingsSection::Mcp, cx)
    });
    handle
        .0
        .clone()
        .update(cx, |state, cx| state.raise_notice(text, Some(action), cx));
}

pub fn pending_mail(cx: &App) -> Vec<MailProposal> {
    handle(cx)
        .map(|api| api.read(cx).hub.pending_mail())
        .unwrap_or_default()
}

pub fn discard_mail(proposal_id: &str, cx: &mut App) {
    let Some(api) = handle(cx) else {
        return;
    };
    api.update(cx, |api, cx| {
        api.hub.resolve_mail(proposal_id, MailOutcome::Discarded);
        cx.notify();
    });
}

/// Approve a pending mail write: carry out the action through the Outlook token, then resolve.
pub fn approve_mail(proposal_id: &str, cx: &mut App) {
    let Some(api) = handle(cx) else {
        return;
    };
    let (hub, source, demo) = {
        let api = api.read(cx);
        (api.hub.clone(), api.source.clone(), api.demo)
    };
    let Some(proposal) = hub.take_mail(proposal_id) else {
        return;
    };
    api.update(cx, |_, cx| cx.notify());
    if !hub.policy().can_mail() {
        hub.resolve_mail(&proposal.id, MailOutcome::Discarded);
        raise(tr("agent_api.mail_off"), cx);
        return;
    }
    // A read request carries no write: approving it opens a short read window.
    if proposal.action.is_read() {
        hub.grant_mail_read(READ_GRANT);
        hub.resolve_mail(&proposal.id, MailOutcome::Allowed);
        return;
    }
    if demo {
        hub.resolve_mail(&proposal.id, done_outcome(&proposal.action));
        return;
    }
    let action = proposal.action.clone();
    let id = proposal.id.clone();
    let summary = proposal.action.summary();
    let receiver = crate::runtime::spawn(async move { run(source, action).await });
    cx.spawn(async move |cx| match receiver.await {
        Ok(Ok(())) => hub.resolve_mail(&id, done_outcome(&proposal.action)),
        outcome => {
            let reason = match outcome {
                Ok(Err(error)) => error,
                _ => tr("state.cancelled"),
            };
            hub.resolve_mail(&id, MailOutcome::Failed);
            let text = tr_with(
                "agent_api.could_not_mail",
                &[("summary", summary.as_str()), ("reason", reason.as_str())],
            );
            cx.update(|cx| raise(text, cx));
        }
    })
    .detach();
}

/// The outcome to report once an action has been carried out.
fn done_outcome(action: &MailAction) -> MailOutcome {
    match action {
        MailAction::Send { .. } => MailOutcome::Sent,
        MailAction::Draft { .. } => MailOutcome::Drafted,
        MailAction::Move { .. } => MailOutcome::Moved,
        MailAction::Read => MailOutcome::Allowed,
    }
}

async fn run(source: std::sync::Arc<dyn TeamsSource>, action: MailAction) -> Result<(), String> {
    match action {
        MailAction::Send { to, subject, body } => source
            .send_mail(to, subject, body)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string()),
        MailAction::Draft { to, subject, body } => source
            .create_draft(to, subject, body)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string()),
        MailAction::Move {
            message_id,
            destination,
        } => source
            .move_mail(message_id, destination)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string()),
        // A read request is granted directly in approve_mail; it never reaches here.
        MailAction::Read => Ok(()),
    }
}

fn raise(text: String, cx: &mut App) {
    if let Some(handle) = cx.try_global::<AppHandle>() {
        handle
            .0
            .clone()
            .update(cx, |state, cx| state.raise_notice(text, None, cx));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use chrono::Utc;
    use mcp::{MailAction, MailProposal};

    use super::unannounced;

    fn proposal(id: &str) -> MailProposal {
        MailProposal {
            id: id.to_owned(),
            action: MailAction::Send {
                to: vec!["a@example.com".to_owned()],
                subject: "Hi".to_owned(),
                body: "Body".to_owned(),
            },
            agent: None,
            session_id: None,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn only_new_mail_proposals_are_announced() {
        let pending = [proposal("a"), proposal("b")];
        let announced = HashSet::from(["a".to_owned()]);
        let fresh: Vec<&str> = unannounced(&announced, &pending)
            .iter()
            .map(|proposal| proposal.id.as_str())
            .collect();
        assert_eq!(fresh, ["b"]);
    }
}
