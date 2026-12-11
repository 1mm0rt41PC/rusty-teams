use std::collections::BTreeSet;

pub const DEFAULT_PORT: u16 = 40615;

/// Names of the write tools whose every call the user can require to be
/// approved in the app, chosen per tool in Settings. They match the MCP tool
/// method names in `tools.rs`.
pub const TOOL_SEND_MAIL: &str = "send_mail";
pub const TOOL_CREATE_DRAFT: &str = "create_draft";
pub const TOOL_MOVE_MAIL: &str = "move_mail";

/// The write tools that support per-tool approval, in the order the settings
/// UI lists them. Only mail writes for now; conversation writes stay governed
/// by the single `review` switch.
pub const REVIEWABLE_TOOLS: [&str; 3] = [TOOL_SEND_MAIL, TOOL_CREATE_DRAFT, TOOL_MOVE_MAIL];

fn default_review_tools() -> BTreeSet<String> {
    REVIEWABLE_TOOLS.iter().map(|tool| (*tool).to_owned()).collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Access {
    #[default]
    None,
    Selected(BTreeSet<String>),
    All,
}

impl Access {
    pub fn allows(&self, conversation_id: &str) -> bool {
        match self {
            Access::None => false,
            Access::Selected(ids) => ids.contains(conversation_id),
            Access::All => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationKind {
    Chat,
    Meeting,
    Channel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPolicy {
    pub enabled: bool,
    pub port: u16,
    pub chats: Access,
    pub channels: Access,
    pub write: bool,
    pub review: bool,
    pub calendar: bool,
    pub transcripts: bool,
    pub meetings: bool,
    pub mail: bool,
    /// Write tools whose every call the user wants to approve in the app.
    /// Defaults to the mail writes, so enabling Mail does not let the agent
    /// send or move mail without a confirmation.
    pub review_tools: BTreeSet<String>,
}

impl Default for AgentPolicy {
    fn default() -> Self {
        AgentPolicy {
            enabled: false,
            port: DEFAULT_PORT,
            chats: Access::None,
            channels: Access::None,
            write: false,
            review: true,
            calendar: false,
            transcripts: false,
            meetings: false,
            mail: false,
            review_tools: default_review_tools(),
        }
    }
}

impl AgentPolicy {
    pub fn access(&self, kind: ConversationKind) -> &Access {
        match kind {
            ConversationKind::Chat | ConversationKind::Meeting => &self.chats,
            ConversationKind::Channel => &self.channels,
        }
    }

    pub fn can_read(&self, kind: ConversationKind, conversation_id: &str) -> bool {
        self.enabled && self.access(kind).allows(conversation_id)
    }

    pub fn can_write(&self, kind: ConversationKind, conversation_id: &str) -> bool {
        self.can_read(kind, conversation_id) && self.write
    }

    pub fn can_organize_meetings(&self) -> bool {
        self.enabled && self.meetings
    }

    /// Mail (read, search, move, send) is a whole-mailbox surface, so it is off
    /// unless explicitly enabled, independent of the per-conversation access.
    pub fn can_mail(&self) -> bool {
        self.enabled && self.mail
    }

    /// Whether a call to this write tool should be held for the user to
    /// approve in the app rather than carried out at once.
    pub fn tool_needs_review(&self, tool: &str) -> bool {
        self.review_tools.contains(tool)
    }

    pub fn can_read_any_kind(&self, conversation_id: &str) -> bool {
        self.enabled
            && (self.chats.allows(conversation_id) || self.channels.allows(conversation_id))
    }

    pub fn readable_ids<'a>(
        &self,
        kind: ConversationKind,
        conversation_ids: impl IntoIterator<Item = &'a str>,
    ) -> Vec<String> {
        conversation_ids
            .into_iter()
            .filter(|conversation_id| self.can_read(kind, conversation_id))
            .map(str::to_owned)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selected(ids: &[&str]) -> Access {
        Access::Selected(ids.iter().map(|id| (*id).to_owned()).collect())
    }

    fn policy(chats: Access, channels: Access, write: bool) -> AgentPolicy {
        AgentPolicy {
            enabled: true,
            chats,
            channels,
            write,
            ..AgentPolicy::default()
        }
    }

    #[test]
    fn read_and_write_follow_scope_and_flags() {
        use ConversationKind::{Channel, Chat, Meeting};
        let cases = [
            (
                policy(Access::None, Access::None, true),
                Chat,
                "a",
                false,
                false,
            ),
            (
                policy(Access::All, Access::None, false),
                Chat,
                "a",
                true,
                false,
            ),
            (
                policy(Access::All, Access::None, true),
                Chat,
                "a",
                true,
                true,
            ),
            (
                policy(selected(&["a"]), Access::None, true),
                Chat,
                "a",
                true,
                true,
            ),
            (
                policy(selected(&["a"]), Access::None, true),
                Chat,
                "b",
                false,
                false,
            ),
            (
                policy(selected(&["a"]), Access::None, true),
                Meeting,
                "a",
                true,
                true,
            ),
            (
                policy(selected(&["a"]), Access::None, true),
                Channel,
                "a",
                false,
                false,
            ),
            (
                policy(Access::None, Access::All, true),
                Channel,
                "a",
                true,
                true,
            ),
            (
                policy(Access::All, selected(&["c"]), false),
                Channel,
                "d",
                false,
                false,
            ),
        ];
        for (policy, kind, id, read, write) in cases {
            assert_eq!(policy.can_read(kind, id), read, "{kind:?} {id}");
            assert_eq!(policy.can_write(kind, id), write, "{kind:?} {id}");
        }
    }

    #[test]
    fn disabled_policy_allows_nothing() {
        let policy = AgentPolicy {
            enabled: false,
            chats: Access::All,
            channels: Access::All,
            write: true,
            ..AgentPolicy::default()
        };
        assert!(!policy.can_read(ConversationKind::Chat, "a"));
        assert!(!policy.can_write(ConversationKind::Channel, "a"));
    }

    #[test]
    fn default_is_closed() {
        let policy = AgentPolicy::default();
        assert_eq!(policy.port, DEFAULT_PORT);
        assert!(
            !policy.enabled
                && !policy.write
                && policy.review
                && !policy.calendar
                && !policy.transcripts
        );
        assert_eq!(policy.chats, Access::None);
        assert_eq!(policy.channels, Access::None);
        assert!(policy.tool_needs_review(TOOL_SEND_MAIL));
        assert!(policy.tool_needs_review(TOOL_CREATE_DRAFT));
        assert!(policy.tool_needs_review(TOOL_MOVE_MAIL));
    }

    #[test]
    fn per_tool_review_follows_the_set() {
        let mut policy = AgentPolicy::default();
        assert!(policy.tool_needs_review(TOOL_SEND_MAIL));
        policy.review_tools.remove(TOOL_SEND_MAIL);
        assert!(!policy.tool_needs_review(TOOL_SEND_MAIL));
        assert!(!policy.tool_needs_review("read_messages"));
        policy.review_tools.insert("read_messages".to_owned());
        assert!(policy.tool_needs_review("read_messages"));
    }

    #[test]
    fn readable_ids_keeps_only_allowed() {
        let policy = policy(selected(&["a", "c"]), Access::None, false);
        assert_eq!(
            policy.readable_ids(ConversationKind::Chat, ["a", "b", "c"]),
            ["a", "c"]
        );
    }
}
