//! A local-only SMTP submission gateway.
//!
//! A normal mail client (Thunderbird, Apple Mail, ...) authenticates with
//! credentials the user sets in Rusty Teams, then submits a message over plain
//! SMTP on loopback. This crate speaks the SMTP side and parses the submitted
//! MIME into an [`OutgoingMail`]; the host app implements [`MailSender`] to send
//! it through the user's mailbox, so the Outlook token never leaves Rusty Teams.
//!
//! SMTP submission is paired with a read-only IMAP server ([`imap`]) so a mail
//! client can also browse and read the mailbox. The servers are transport-only:
//! the caller binds the listeners (loopback), and nothing here reaches the
//! network.

mod auth;
mod imap;
mod outgoing;
mod smtp;
mod tls;

pub use auth::Credentials;
pub use imap::{
    Address, Envelope, Folder, MailStore, Mailbox, MailboxStatus, Message, StoreError,
    serve_imap_connection,
};
pub use outgoing::{Attachment, OutgoingMail, ParseError, parse};
pub use smtp::{GatewayHandle, MailSender, SendError, serve_connection, start, start_imap};
pub use tls::{SelfSigned, TlsConfig, TlsError, generate_self_signed, server_config_from_pem};
