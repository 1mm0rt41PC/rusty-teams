//! A local-only SMTP submission gateway.
//!
//! A normal mail client (Thunderbird, Apple Mail, ...) authenticates with
//! credentials the user sets in Rusty Teams, then submits a message over plain
//! SMTP on loopback. This crate speaks the SMTP side and parses the submitted
//! MIME into an [`OutgoingMail`]; the host app implements [`MailSender`] to send
//! it through the user's mailbox, so the Outlook token never leaves Rusty Teams.
//!
//! Phase 1 is SMTP only (IMAP comes later). The server is transport-only: the
//! caller binds the listener (loopback), and nothing here reaches the network.

mod auth;
mod outgoing;
mod smtp;

pub use auth::Credentials;
pub use outgoing::{Attachment, OutgoingMail, ParseError, parse};
pub use smtp::{GatewayHandle, MailSender, SendError, serve_connection, start};
