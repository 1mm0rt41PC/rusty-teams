//! The user's answers to agents that ask for their mailbox or calendar.

use gpui_kit::*;
use mcp::{ApprovalChoice, ApprovalRequest, Capability, Grant};

use super::handle;

/// Set to 1 with `--demo` to show an approval request, for screenshots of the toast.
pub const DEMO_APPROVAL_ENV: &str = "RUSTY_TEAMS_DEMO_APPROVAL";

pub fn pending_approvals(cx: &App) -> Vec<ApprovalRequest> {
    handle(cx)
        .map(|api| api.read(cx).hub.pending_approvals())
        .unwrap_or_default()
}

pub fn answer_approval(request_id: &str, choice: ApprovalChoice, cx: &mut App) {
    let Some(api) = handle(cx) else {
        return;
    };
    api.update(cx, |api, cx| {
        api.hub.answer_approval(request_id, choice);
        cx.notify();
    });
}

pub fn approval_grants(cx: &App) -> Vec<(Capability, Grant)> {
    handle(cx)
        .map(|api| api.read(cx).hub.approval_grants())
        .unwrap_or_default()
}

pub fn revoke_approval(capability: Capability, cx: &mut App) {
    let Some(api) = handle(cx) else {
        return;
    };
    api.update(cx, |api, cx| {
        api.hub.revoke_approval(capability);
        cx.notify();
    });
}

pub(super) fn seed_demo(hub: &mcp::AgentHub) {
    if std::env::var(DEMO_APPROVAL_ENV).ok().as_deref() != Some("1") {
        return;
    }
    let _ = hub.ask_approval(
        Capability::MailSend,
        Some("claude".to_owned()),
        "Send an email",
        vec![
            "To: mara.berg@example.com".to_owned(),
            "Subject: Release notes for 0.7".to_owned(),
            "Hi Mara, the notes are ready for review. I added the calendar fixes and the new MCP tools...".to_owned(),
        ],
        "demo",
    );
}
