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
    REVIEWABLE_TOOLS
        .iter()
        .map(|tool| (*tool).to_owned())
        .collect()
}

/// Loopback hosts an extra MCP origin may use. A browser-based MCP client
/// served from one of these on any port can be allowed to reach the server;
/// any other host is rejected, so rmcp's DNS-rebinding guard stays intact.
const LOOPBACK_ORIGIN_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "[::1]"];

fn split_host_port(authority: &str) -> Option<(String, &str)> {
    if let Some(rest) = authority.strip_prefix('[') {
        // IPv6 literal, e.g. [::1]:8480
        let (host, after) = rest.split_once(']')?;
        let port = after.strip_prefix(':')?;
        Some((format!("[{host}]"), port))
    } else {
        let (host, port) = authority.rsplit_once(':')?;
        (!host.is_empty()).then(|| (host.to_owned(), port))
    }
}

/// Normalize a user-entered origin to the canonical form an `Origin` header
/// carries (`scheme://host:port`, lowercased, no trailing slash), returning
/// `None` unless it is an `http`/`https` loopback origin with an explicit,
/// non-zero port. Used both to validate the Settings field and, defensively,
/// when the server builds its allow-list, so a non-loopback origin can never
/// be honored even if it somehow reaches the stored set.
pub fn normalize_loopback_origin(input: &str) -> Option<String> {
    let trimmed = input.trim().trim_end_matches('/');
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    // No path, query, fragment or credentials: an Origin is host:port only.
    if rest.contains(['/', '?', '#', '@']) {
        return None;
    }
    let (host, port) = split_host_port(rest)?;
    let host = host.to_ascii_lowercase();
    if !LOOPBACK_ORIGIN_HOSTS.contains(&host.as_str()) {
        return None;
    }
    let port: u16 = port.parse().ok().filter(|p| *p != 0)?;
    Some(format!("{scheme}://{host}:{port}"))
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
    /// Conversations with a running write window: readable and writable while it lasts.
    pub granted: BTreeSet<String>,
    pub mail: bool,
    /// Write tools whose every call the user wants to approve in the app.
    /// Defaults to the mail writes, so enabling Mail does not let the agent
    /// send or move mail without a confirmation.
    pub review_tools: BTreeSet<String>,
    /// Extra loopback origins the local server accepts besides its own
    /// `http://127.0.0.1:{port}` / `http://localhost:{port}`. Lets a
    /// browser-based MCP client served from another loopback port (say
    /// `http://127.0.0.1:8480`) reach the server without weakening the
    /// rebinding guard: only loopback origins are ever kept here.
    pub extra_origins: BTreeSet<String>,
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
            granted: BTreeSet::new(),
            mail: false,
            review_tools: default_review_tools(),
            extra_origins: BTreeSet::new(),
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
        self.enabled
            && (self.access(kind).allows(conversation_id) || self.granted.contains(conversation_id))
    }

    pub fn can_write(&self, kind: ConversationKind, conversation_id: &str) -> bool {
        self.can_read(kind, conversation_id)
            && (self.write || self.granted.contains(conversation_id))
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

    /// The configured extra origins, normalized and filtered to loopback only.
    /// Defensive: even if the stored set holds a stale non-loopback entry, it
    /// is dropped here so the server never advertises it.
    pub fn extra_allowed_origins(&self) -> Vec<String> {
        self.extra_origins
            .iter()
            .filter_map(|origin| normalize_loopback_origin(origin))
            .collect()
    }

    pub fn can_read_any_kind(&self, conversation_id: &str) -> bool {
        self.enabled
            && (self.chats.allows(conversation_id)
                || self.channels.allows(conversation_id)
                || self.granted.contains(conversation_id))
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
    fn a_write_window_opens_one_conversation_for_reading_and_writing() {
        let mut policy = policy(Access::None, Access::None, false);
        policy.granted.insert("c1".to_owned());
        assert!(policy.can_read(ConversationKind::Chat, "c1"));
        assert!(policy.can_write(ConversationKind::Channel, "c1"));
        assert!(policy.can_read_any_kind("c1"));
        assert!(!policy.can_read(ConversationKind::Chat, "c2"));
        policy.enabled = false;
        assert!(!policy.can_write(ConversationKind::Chat, "c1"));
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
        assert!(policy.extra_origins.is_empty());
        assert!(policy.extra_allowed_origins().is_empty());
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
    fn only_loopback_origins_with_a_port_are_accepted() {
        let cases = [
            ("http://127.0.0.1:8480", Some("http://127.0.0.1:8480")),
            ("http://127.0.0.1:8480/", Some("http://127.0.0.1:8480")),
            ("  HTTP://LocalHost:8480  ", Some("http://localhost:8480")),
            ("https://127.0.0.1:443", Some("https://127.0.0.1:443")),
            ("http://[::1]:8480", Some("http://[::1]:8480")),
            // No port, so nothing to pin the client to.
            ("http://127.0.0.1", None),
            // Not loopback.
            ("http://evil.example:8480", None),
            ("http://10.0.0.5:8480", None),
            // Not a bare origin.
            ("http://127.0.0.1:8480/path", None),
            ("http://user@127.0.0.1:8480", None),
            // Bad scheme or port.
            ("ftp://127.0.0.1:8480", None),
            ("http://127.0.0.1:0", None),
            ("http://127.0.0.1:not-a-port", None),
            ("null", None),
            ("", None),
        ];
        for (input, want) in cases {
            assert_eq!(
                normalize_loopback_origin(input).as_deref(),
                want,
                "{input:?}"
            );
        }
    }

    #[test]
    fn extra_allowed_origins_drops_stale_non_loopback_entries() {
        let policy = AgentPolicy {
            extra_origins: ["http://127.0.0.1:8480", "http://evil.example:9000"]
                .iter()
                .map(|origin| (*origin).to_owned())
                .collect(),
            ..AgentPolicy::default()
        };
        assert_eq!(
            policy.extra_allowed_origins(),
            vec!["http://127.0.0.1:8480".to_owned()]
        );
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
