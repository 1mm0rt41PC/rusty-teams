mod approvals;
mod auth;
mod hub;
pub mod install;
mod meetings;
mod policy;
mod remote;
mod server;
mod settings;
mod source;
mod tools;
mod workspace_tools;

pub use approvals::{ApprovalChoice, ApprovalRequest, Capability, Grant, REQUEST_LIFETIME_MINUTES};
pub use auth::{normalize_origin, parse_origins};
pub use hub::{
    AgentHub, CaptionLine, Event, EventKind, FreeWriting, FreeWritingAsk, MeetingOutcome,
    MeetingProposal, NewProposal, NewReactionProposal, Outcome, Proposal, ProposalImage,
    ProposalMention, ReactionOutcome, ReactionProposal, UiEvent, Wakeup,
};
pub use policy::{Access, AgentPolicy, ConversationKind, DEFAULT_PORT};
pub use remote::{ListedTool, ToolSession};
pub use server::{ServerError, ServerHandle, start};
pub use settings::{
    load as load_policy, load_or_create_token, regenerate_token, save as save_policy,
};
pub use source::{
    BusySlot, CalendarEntry, CalendarEventChanges, CreatedMeeting, EncodedImage, EventPerson,
    EventResponse, FileInfo, ForwardedInfo, ImageInfo, ImageKind, Invitee, LinkInfo,
    MailAttachmentInfo, MailContent, MailDraft, MailFilter, MailFolderInfo, MailItem, MailPerson,
    MailSent, Meeting, MeetingDraft, MentionInfo, MessageExtras, NewCalendarEvent,
    PersonAvailability, QuoteInfo, ReactionInfo, SourceError, SourceFuture, TeamsSource,
    Transcript, TranscriptTurn,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpEndpoint {
    pub url: String,
    pub token: String,
}
