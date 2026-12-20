use std::collections::HashSet;

use gpui_kit::*;
use mcp::{MailAction, MailOutcome, MailProposal, TeamsSource};

use super::handle;
use crate::app_state::AppHandle;
use crate::notice::NoticeAction;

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
    let text = format!(
        "{} proposes to {}",
        super::agent_label(proposal.agent.as_deref()),
        proposal.action.summary()
    );
    let action = NoticeAction::new("Review", |state, cx| state.open_mail(cx));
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
        hub.resolve_mail(&proposal.id, MailOutcome::Failed);
        raise(
            format!(
                "Mail is off - {} was not carried out",
                proposal.action.summary()
            ),
            cx,
        );
        return;
    }
    let done = done_outcome(&proposal.action);
    if demo {
        hub.resolve_mail(&proposal.id, done);
        return;
    }
    let action = proposal.action.clone();
    let summary = action.summary();
    let receiver = crate::runtime::spawn(async move { perform(source.as_ref(), action).await });
    cx.spawn(async move |cx| match receiver.await {
        Ok(Ok(())) => hub.resolve_mail(&proposal.id, done),
        outcome => {
            let reason = match outcome {
                Ok(Err(error)) => error,
                _ => "cancelled".to_owned(),
            };
            hub.resolve_mail(&proposal.id, MailOutcome::Failed);
            let text = format!("Could not {summary}: {reason}");
            cx.update(|cx| raise(text, cx));
        }
    })
    .detach();
}

/// The outcome that stands for a successfully carried-out action.
fn done_outcome(action: &MailAction) -> MailOutcome {
    match action {
        MailAction::Send { .. } => MailOutcome::Sent,
        MailAction::Draft { .. } => MailOutcome::Drafted,
        MailAction::Move { .. } => MailOutcome::Moved,
    }
}

async fn perform(source: &super::source::AppSource, action: MailAction) -> Result<(), String> {
    let to_error = |error: mcp::SourceError| error.to_string();
    match action {
        MailAction::Send { to, subject, body } => {
            source.send_mail(to, subject, body).await.map_err(to_error)
        }
        MailAction::Draft { to, subject, body } => source
            .create_draft(to, subject, body)
            .await
            .map(|_| ())
            .map_err(to_error),
        MailAction::Move {
            message_id,
            destination,
        } => source
            .move_mail(message_id, destination)
            .await
            .map(|_| ())
            .map_err(to_error),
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

    #[test]
    fn a_send_action_summarizes_recipients_and_subject() {
        let summary = proposal("a").action.summary();
        assert!(summary.contains("a@example.com") && summary.contains("Hi"));
    }
}
