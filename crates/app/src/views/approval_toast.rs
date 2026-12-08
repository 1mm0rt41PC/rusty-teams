//! A toast per agent request (top right, clear of the message cards bottom right) to use the mailbox or calendar: allow once, for 10 minutes,
//! for an hour, always, or deny. Closing it denies. The OS notification center gets a copy
//! of the text, so the request is seen while the window is in the background.

use std::collections::BTreeSet;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::{WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use mcp::{ApprovalChoice, ApprovalRequest};

use crate::agent_api::{self, approvals};
use crate::theme;

pub const APPROVAL_TOAST: &str = "mcp/approval-toast";
/// The agent name is what the caller claims, so a window is not tied to it.
const WINDOW_NOTE: &str = "10 min, 1 hour and Always also let every other connected agent do this.";

struct ApprovalToast;
struct ApprovalSystemNote;

const CHOICES: [(&str, &str, ApprovalChoice); 4] = [
    ("approval-once", "Once", ApprovalChoice::Once),
    ("approval-10m", "10 min", ApprovalChoice::TenMinutes),
    ("approval-1h", "1 hour", ApprovalChoice::OneHour),
    ("approval-always", "Always", ApprovalChoice::Always),
];

pub fn title(request: &ApprovalRequest) -> String {
    format!(
        "{} wants to {}",
        agent_api::agent_label(request.agent.as_deref()),
        request.capability.label()
    )
}

#[derive(Default)]
pub struct ApprovalToasts {
    shown: BTreeSet<String>,
}

impl ApprovalToasts {
    pub fn sync(&mut self, pending: &[ApprovalRequest], window: &mut Window, cx: &mut App) {
        let current: BTreeSet<String> = pending.iter().map(|request| request.id.clone()).collect();
        for gone in self.shown.difference(&current) {
            let key = SharedString::from(gone.clone());
            window.defer(cx, move |window, cx| {
                window.remove_notification1::<ApprovalToast>(key, cx)
            });
        }
        for request in pending
            .iter()
            .filter(|request| !self.shown.contains(&request.id))
        {
            let (toast, system_note) = (toast(request.clone()), system_note(request));
            window.defer(cx, move |window, cx| {
                window.push_notification(system_note, cx);
                window.push_notification(toast, cx);
            });
        }
        self.shown = current;
    }
}

fn choice_button(
    request_id: &str,
    id: &'static str,
    label: &'static str,
    choice: ApprovalChoice,
) -> Button {
    let request_id = request_id.to_owned();
    let button = Button::new(id).label(label).compact();
    let button = if choice == ApprovalChoice::Once {
        button.primary()
    } else {
        button.outline()
    };
    button.on_click(move |_, _, cx| approvals::answer_approval(&request_id, choice, cx))
}

/// The OS notification center gets the text only; the answer buttons live in the app toast.
fn system_note(request: &ApprovalRequest) -> Notification {
    let summary = std::iter::once(request.action.clone())
        .chain(request.details.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n");
    Notification::new()
        .id1::<ApprovalSystemNote>(SharedString::from(request.id.clone()))
        .title(title(request))
        .message(summary)
        .system()
}

fn toast(request: ApprovalRequest) -> Notification {
    let id = request.id.clone();
    let closed_id = request.id.clone();
    let mut notification = Notification::new()
        .id1::<ApprovalToast>(SharedString::from(id.clone()))
        .placement(Anchor::TopRight)
        .title(title(&request))
        .autohide(false)
        .content(move |_, _, _| {
            let reaches_others = request.capability.reaches_others();
            v_flex()
                .gap(px(4.))
                .debug_selector(|| APPROVAL_TOAST.into())
                .child(div().text_size(px(13.)).child(request.action.clone()))
                .children(request.details.iter().map(|detail| {
                    div()
                        .text_size(px(12.))
                        .text_color(theme::text_muted())
                        .whitespace_normal()
                        .child(detail.clone())
                }))
                .when(reaches_others, |column| {
                    column.child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::amber())
                            .child("Other people will see this"),
                    )
                })
                .child(
                    h_flex()
                        .pt(px(4.))
                        .gap(px(6.))
                        .flex_wrap()
                        .children(CHOICES.map(|(button_id, label, choice)| {
                            choice_button(&request.id, button_id, label, choice)
                        }))
                        .child(
                            Button::new("approval-deny")
                                .label("Deny")
                                .compact()
                                .ghost()
                                .on_click({
                                    let id = request.id.clone();
                                    move |_, _, cx| {
                                        approvals::answer_approval(&id, ApprovalChoice::Deny, cx)
                                    }
                                }),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(theme::text_muted())
                        .whitespace_normal()
                        .child(WINDOW_NOTE),
                )
                .into_any_element()
        });
    notification = notification
        .on_close(move |_, cx| approvals::answer_approval(&closed_id, ApprovalChoice::Deny, cx));
    notification
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use mcp::{ApprovalRequest, Capability};

    use super::title;

    #[test]
    fn the_title_names_the_agent_and_what_it_wants() {
        let request = ApprovalRequest {
            id: "r".to_owned(),
            capability: Capability::MailSend,
            agent: Some("claude".to_owned()),
            action: "Send an email".to_owned(),
            details: Vec::new(),
            created_at: Utc::now(),
        };
        assert_eq!(title(&request), "Claude wants to send email as you");
    }
}
