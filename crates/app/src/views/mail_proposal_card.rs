use std::rc::Rc;

use chrono::Utc;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::*;
use mcp::{MailAction, MailProposal};

use super::proposal_card::{CardAction, age_label, card_button};
use crate::agent_api::{self, mail_actions};
use crate::i18n::tr;
use crate::theme;

pub const MAIL_PROPOSAL_CARD: &str = "mail/mail-proposal";
const CARD_MARGIN: f32 = 12.;
const CARD_PADDING: f32 = 12.;
const CARD_GAP: f32 = 6.;
const CARD_RADIUS: f32 = 10.;
const BODY_LINES: usize = 3;

/// Title and the line under it for each kind of mail action.
fn headline(action: &MailAction) -> (String, String) {
    match action {
        MailAction::Send { to, subject, .. } => {
            (subject.clone(), format!("To {}", to.join(", ")))
        }
        MailAction::Draft { to, subject, .. } => {
            let recipients = if to.is_empty() {
                "No recipients".to_owned()
            } else {
                format!("To {}", to.join(", "))
            };
            (format!("Draft: {subject}"), recipients)
        }
        MailAction::Move { destination, .. } => {
            ("Move a message".to_owned(), format!("To folder {destination}"))
        }
    }
}

fn body_excerpt(action: &MailAction) -> Option<String> {
    let body = match action {
        MailAction::Send { body, .. } | MailAction::Draft { body, .. } => body,
        MailAction::Move { .. } => return None,
    };
    let lines: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let mut excerpt = lines[..lines.len().min(BODY_LINES)].join("\n");
    if lines.len() > BODY_LINES {
        excerpt.push_str(" ...");
    }
    Some(excerpt)
}

fn card(proposal: &MailProposal, now: chrono::DateTime<Utc>) -> Div {
    let agent = agent_api::agent_label(proposal.agent.as_deref());
    let (title, line) = headline(&proposal.action);
    let (approve_id, discard_id) = (proposal.id.clone(), proposal.id.clone());
    let approve: CardAction = Rc::new(move |_, cx| mail_actions::approve_mail(&approve_id, cx));
    let discard: CardAction = Rc::new(move |_, cx| mail_actions::discard_mail(&discard_id, cx));
    v_flex()
        .flex_none()
        .mx(px(CARD_MARGIN))
        .mt(px(CARD_MARGIN))
        .p(px(CARD_PADDING))
        .gap(px(CARD_GAP))
        .rounded(px(CARD_RADIUS))
        .bg(theme::row_hover())
        .debug_selector(|| MAIL_PROPOSAL_CARD.into())
        .child(
            div()
                .text_size(px(12.))
                .text_color(theme::accent_text())
                .child(format!(
                    "{agent} proposes a mail action - {}",
                    age_label(proposal.created_at, now)
                )),
        )
        .child(
            div()
                .text_size(px(14.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(
            div()
                .text_size(px(13.))
                .text_color(theme::text_muted())
                .child(line),
        )
        .children(body_excerpt(&proposal.action).map(|excerpt| {
            div()
                .text_size(px(12.))
                .text_color(theme::text_muted())
                .whitespace_normal()
                .child(excerpt)
        }))
        .child(
            h_flex()
                .pt(px(2.))
                .gap(px(8.))
                .child(card_button(
                    "mail-proposal-approve",
                    SharedString::from("Approve"),
                    theme::accent(),
                    theme::on_accent(),
                    approve,
                ))
                .child(card_button(
                    "mail-proposal-discard",
                    tr("proposal.discard"),
                    theme::surface_raised(),
                    theme::text(),
                    discard,
                )),
        )
}

pub fn mail_proposal_cards(cx: &App) -> Vec<AnyElement> {
    let now = Utc::now();
    mail_actions::pending_mail(cx)
        .iter()
        .map(|proposal| {
            card(proposal, now)
                .id(SharedString::from(proposal.id.clone()))
                .into_any_element()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use mcp::{MailAction, MailProposal};

    use super::{body_excerpt, headline};

    fn send(subject: &str, body: &str) -> MailProposal {
        MailProposal {
            id: "p1".to_owned(),
            action: MailAction::Send {
                to: vec!["a@example.com".to_owned()],
                subject: subject.to_owned(),
                body: body.to_owned(),
            },
            agent: Some("claude".to_owned()),
            session_id: None,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn a_send_card_shows_subject_recipients_and_a_body_excerpt() {
        let proposal = send("Report", "line one\n\nline two\nline three\nline four");
        let (title, line) = headline(&proposal.action);
        assert_eq!(title, "Report");
        assert!(line.contains("a@example.com"));
        assert_eq!(
            body_excerpt(&proposal.action).as_deref(),
            Some("line one\nline two\nline three ...")
        );
    }

    #[test]
    fn a_move_card_has_no_body() {
        let proposal = MailProposal {
            action: MailAction::Move {
                message_id: "m1".to_owned(),
                destination: "archive".to_owned(),
            },
            ..send("x", "y")
        };
        let (title, line) = headline(&proposal.action);
        assert_eq!(title, "Move a message");
        assert!(line.contains("archive"));
        assert_eq!(body_excerpt(&proposal.action), None);
    }
}
