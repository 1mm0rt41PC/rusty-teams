//! A minimal, read-only IMAP server for the local mail gateway.
//!
//! It speaks enough of IMAP4rev1 for a normal mail client to browse and read
//! the signed-in mailbox over loopback: `CAPABILITY`, `LOGIN`, `LIST`/`LSUB`,
//! `SELECT`/`EXAMINE`, `SEARCH`, `FETCH`/`UID FETCH`, `NOOP`, `CLOSE`,
//! `LOGOUT`. Everything that would change the mailbox (`APPEND`, `STORE`,
//! `EXPUNGE`, `CREATE`, ...) is refused — the mailbox is exposed read-only, and
//! the account token stays inside the app.
//!
//! The mailbox data comes from a [`MailStore`], implemented by the app against
//! the Outlook token. Command arguments are parsed line-based (quoted strings
//! and atoms); IMAP literals (`{n}`) are not accepted, which is enough for the
//! commands a client sends to read mail.

use std::fmt;
use std::future::Future;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use crate::auth::Credentials;

/// The read-only mailbox the IMAP server exposes.
pub trait MailStore: Clone + Send + Sync + 'static {
    /// The mailbox folders, as IMAP mailbox names (e.g. `INBOX`, `Sent`).
    fn folders(&self) -> impl Future<Output = Result<Vec<Folder>, StoreError>> + Send;

    /// Open a folder: a snapshot of its messages, ordered by UID ascending.
    fn open(&self, folder: String) -> impl Future<Output = Result<Mailbox, StoreError>> + Send;

    /// The raw RFC822/MIME bytes of one message in a folder.
    fn body(
        &self,
        folder: String,
        uid: u32,
    ) -> impl Future<Output = Result<Vec<u8>, StoreError>> + Send;
}

#[derive(Debug)]
pub struct StoreError(String);

impl StoreError {
    pub fn new(message: impl Into<String>) -> Self {
        StoreError(message.into())
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl std::error::Error for StoreError {}

#[derive(Clone, Debug)]
pub struct Folder {
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct Mailbox {
    /// Stable across sessions as long as UIDs keep their meaning.
    pub uid_validity: u32,
    /// Messages ordered by UID ascending; the position (1-based) is the IMAP
    /// sequence number.
    pub messages: Vec<Message>,
}

#[derive(Clone, Debug)]
pub struct Message {
    pub uid: u32,
    pub seen: bool,
    /// RFC3339 timestamp, formatted for `INTERNALDATE` on the wire.
    pub internal_date: Option<String>,
    pub size: u32,
    pub envelope: Envelope,
}

#[derive(Clone, Debug, Default)]
pub struct Envelope {
    pub date: Option<String>,
    pub subject: Option<String>,
    pub from: Vec<Address>,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub message_id: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Address {
    pub name: Option<String>,
    pub email: String,
}

// Plain LOGIN is accepted because the server is loopback-only; no LOGINDISABLED.
const CAPABILITY: &str = "IMAP4rev1 AUTH=PLAIN";

/// Serve one IMAP connection until the client logs out or disconnects. `stream`
/// must be a loopback connection; the caller enforces that.
pub async fn serve_imap_connection<S: MailStore>(
    stream: TcpStream,
    credentials: &Credentials,
    store: &S,
) -> std::io::Result<()> {
    let (read_half, mut write) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    // The greeting advertises PLAIN auth; LOGIN over loopback is accepted too.
    write
        .write_all(format!("* OK [CAPABILITY {CAPABILITY}] Rusty Teams IMAP ready\r\n").as_bytes())
        .await?;
    write.flush().await?;

    let mut session = Session::new();
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line).await?;
        if read == 0 {
            return Ok(()); // client disconnected
        }
        let command = line.trim_end_matches(['\r', '\n']);
        let Some((tag, rest)) = split_tag(command) else {
            // A line with no tag is a protocol error we cannot attribute.
            write.write_all(b"* BAD missing command tag\r\n").await?;
            write.flush().await?;
            continue;
        };
        let mut response = String::new();
        let keep_open =
            handle_command(tag, rest, credentials, store, &mut session, &mut response).await;
        write.write_all(response.as_bytes()).await?;
        write.flush().await?;
        if !keep_open {
            return Ok(());
        }
    }
}

struct Session {
    authenticated: bool,
    selected: Option<(String, Mailbox)>,
}

impl Session {
    fn new() -> Self {
        Session {
            authenticated: false,
            selected: None,
        }
    }
}

/// Handle one command, appending the full (possibly multi-line) response to
/// `out`. Returns false when the connection should close (LOGOUT).
async fn handle_command<S: MailStore>(
    tag: &str,
    rest: &str,
    credentials: &Credentials,
    store: &S,
    session: &mut Session,
    out: &mut String,
) -> bool {
    let (word, args) = split_word(rest);
    let word = word.to_ascii_uppercase();

    match word.as_str() {
        "CAPABILITY" => {
            out.push_str(&format!(
                "* CAPABILITY {CAPABILITY}\r\n{tag} OK CAPABILITY completed\r\n"
            ));
            true
        }
        "NOOP" | "CHECK" => {
            out.push_str(&format!("{tag} OK {word} completed\r\n"));
            true
        }
        "LOGOUT" => {
            out.push_str("* BYE Rusty Teams IMAP signing off\r\n");
            out.push_str(&format!("{tag} OK LOGOUT completed\r\n"));
            false
        }
        "LOGIN" => {
            handle_login(tag, args, credentials, session, out);
            true
        }
        "AUTHENTICATE" => {
            // LOGIN is the supported path; keep AUTHENTICATE from hanging a client.
            out.push_str(&format!("{tag} NO use LOGIN over the local gateway\r\n"));
            true
        }
        _ if !session.authenticated => {
            out.push_str(&format!("{tag} NO please LOGIN first\r\n"));
            true
        }
        "LIST" | "LSUB" => {
            handle_list(tag, &word, store, out).await;
            true
        }
        "SELECT" | "EXAMINE" => {
            handle_select(tag, &word, args, store, session, out).await;
            true
        }
        "CLOSE" => {
            session.selected = None;
            out.push_str(&format!("{tag} OK CLOSE completed\r\n"));
            true
        }
        "SEARCH" => {
            handle_search(tag, args, false, session, out);
            true
        }
        "FETCH" => {
            handle_fetch(tag, args, false, store, session, out).await;
            true
        }
        "UID" => {
            let (sub, uid_args) = split_word(args);
            match sub.to_ascii_uppercase().as_str() {
                "FETCH" => handle_fetch(tag, uid_args, true, store, session, out).await,
                "SEARCH" => handle_search(tag, uid_args, true, session, out),
                other => {
                    out.push_str(&format!("{tag} BAD UID {other} not supported\r\n"));
                }
            }
            true
        }
        // Anything that would modify the mailbox, or that we don't implement.
        "APPEND" | "STORE" | "EXPUNGE" | "CREATE" | "DELETE" | "RENAME" | "SUBSCRIBE"
        | "UNSUBSCRIBE" | "COPY" => {
            out.push_str(&format!("{tag} NO the gateway mailbox is read-only\r\n"));
            true
        }
        other => {
            out.push_str(&format!("{tag} BAD {other} not supported\r\n"));
            true
        }
    }
}

fn handle_login(
    tag: &str,
    args: &str,
    credentials: &Credentials,
    session: &mut Session,
    out: &mut String,
) {
    let (user, rest) = parse_astring(args);
    let (pass, _) = parse_astring(rest.trim_start());
    match (user, pass) {
        (Some(user), Some(pass)) if credentials.matches(&user, &pass) => {
            session.authenticated = true;
            out.push_str(&format!("{tag} OK LOGIN completed\r\n"));
        }
        _ => {
            out.push_str(&format!("{tag} NO LOGIN failed\r\n"));
        }
    }
}

async fn handle_list<S: MailStore>(tag: &str, word: &str, store: &S, out: &mut String) {
    match store.folders().await {
        Ok(folders) => {
            for folder in &folders {
                out.push_str(&format!(
                    "* {word} (\\HasNoChildren) \"/\" {}\r\n",
                    quoted(&folder.name)
                ));
            }
            out.push_str(&format!("{tag} OK {word} completed\r\n"));
        }
        Err(error) => out.push_str(&format!("{tag} NO {error}\r\n")),
    }
}

async fn handle_select<S: MailStore>(
    tag: &str,
    word: &str,
    args: &str,
    store: &S,
    session: &mut Session,
    out: &mut String,
) {
    let Some(name) = parse_astring(args).0 else {
        out.push_str(&format!("{tag} BAD {word} needs a mailbox\r\n"));
        return;
    };
    match store.open(name.clone()).await {
        Ok(mailbox) => {
            let exists = mailbox.messages.len();
            let uid_next = mailbox.messages.iter().map(|m| m.uid).max().unwrap_or(0) + 1;
            let uid_validity = mailbox.uid_validity;
            out.push_str(&format!("* {exists} EXISTS\r\n"));
            out.push_str("* 0 RECENT\r\n");
            out.push_str("* FLAGS (\\Seen)\r\n");
            out.push_str("* OK [PERMANENTFLAGS ()] read-only\r\n");
            out.push_str(&format!("* OK [UIDVALIDITY {uid_validity}] validity\r\n"));
            out.push_str(&format!("* OK [UIDNEXT {uid_next}] next uid\r\n"));
            // The gateway never writes, so a mailbox is always READ-ONLY.
            out.push_str(&format!("{tag} OK [READ-ONLY] {word} completed\r\n"));
            session.selected = Some((name, mailbox));
        }
        Err(error) => out.push_str(&format!("{tag} NO {error}\r\n")),
    }
}

fn handle_search(tag: &str, args: &str, by_uid: bool, session: &mut Session, out: &mut String) {
    let Some((_, mailbox)) = &session.selected else {
        out.push_str(&format!("{tag} NO no mailbox selected\r\n"));
        return;
    };
    let upper = args.to_ascii_uppercase();
    // Only ALL (and the implicit no-criteria) is supported; anything else would
    // silently mislead a client, so refuse it.
    let all = upper.trim().is_empty() || upper.split_whitespace().all(|token| token == "ALL");
    if !all {
        out.push_str(&format!("{tag} NO only SEARCH ALL is supported\r\n"));
        return;
    }
    let ids: Vec<String> = mailbox
        .messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            if by_uid {
                message.uid.to_string()
            } else {
                (index + 1).to_string()
            }
        })
        .collect();
    if ids.is_empty() {
        out.push_str("* SEARCH\r\n");
    } else {
        out.push_str(&format!("* SEARCH {}\r\n", ids.join(" ")));
    }
    out.push_str(&format!("{tag} OK SEARCH completed\r\n"));
}

async fn handle_fetch<S: MailStore>(
    tag: &str,
    args: &str,
    by_uid: bool,
    store: &S,
    session: &mut Session,
    out: &mut String,
) {
    let Some((folder, mailbox)) = session.selected.clone() else {
        out.push_str(&format!("{tag} NO no mailbox selected\r\n"));
        return;
    };
    let (set_str, items_str) = split_word(args);
    let Some(set) = SequenceSet::parse(set_str) else {
        out.push_str(&format!("{tag} BAD cannot parse the message set\r\n"));
        return;
    };
    let items = FetchItems::parse(items_str, by_uid);

    // Resolve the set to (sequence number, message) pairs.
    let selected: Vec<(usize, &Message)> = mailbox
        .messages
        .iter()
        .enumerate()
        .filter(|(index, message)| {
            let key = if by_uid {
                message.uid
            } else {
                (index + 1) as u32
            };
            set.contains(key)
        })
        .map(|(index, message)| (index + 1, message))
        .collect();

    for (seq, message) in selected {
        let mut parts: Vec<String> = Vec::new();
        if items.uid {
            parts.push(format!("UID {}", message.uid));
        }
        if items.flags {
            parts.push(format!(
                "FLAGS ({})",
                if message.seen { "\\Seen" } else { "" }
            ));
        }
        if items.internaldate {
            parts.push(format!(
                "INTERNALDATE {}",
                quoted(message.internal_date.as_deref().unwrap_or(""))
            ));
        }
        if items.size {
            parts.push(format!("RFC822.SIZE {}", message.size));
        }
        if items.envelope {
            parts.push(format!("ENVELOPE {}", format_envelope(&message.envelope)));
        }
        // A body fetch carries its own literal, so emit the line in pieces.
        let body = if items.body {
            match store.body(folder.clone(), message.uid).await {
                Ok(bytes) => Some(bytes),
                Err(error) => {
                    out.push_str(&format!("{tag} NO {error}\r\n"));
                    return;
                }
            }
        } else {
            None
        };

        out.push_str(&format!("* {seq} FETCH ("));
        out.push_str(&parts.join(" "));
        if let Some(bytes) = body {
            if !parts.is_empty() {
                out.push(' ');
            }
            out.push_str(&format!("{} {{{}}}\r\n", items.body_name, bytes.len()));
            out.push_str(&String::from_utf8_lossy(&bytes));
        }
        out.push_str(")\r\n");
    }
    out.push_str(&format!("{tag} OK FETCH completed\r\n"));
}

/// Which FETCH items the client asked for (a pragmatic subset).
struct FetchItems {
    uid: bool,
    flags: bool,
    internaldate: bool,
    size: bool,
    envelope: bool,
    body: bool,
    /// The response name for the body part, echoing what the client requested.
    body_name: String,
}

impl FetchItems {
    fn parse(items: &str, by_uid: bool) -> Self {
        let upper = items.to_ascii_uppercase();
        // Expand the standard macros.
        let (mut flags, mut internaldate, mut size, mut envelope, mut body) =
            (false, false, false, false, false);
        if upper.contains("ALL") || upper.contains("FAST") || upper.contains("FULL") {
            flags = true;
            internaldate = true;
            size = true;
        }
        if upper.contains("ALL") || upper.contains("FULL") {
            envelope = true;
        }
        if upper.contains("FULL") {
            body = true;
        }
        if upper.contains("FLAGS") {
            flags = true;
        }
        if upper.contains("INTERNALDATE") {
            internaldate = true;
        }
        if upper.contains("RFC822.SIZE") {
            size = true;
        }
        if upper.contains("ENVELOPE") {
            envelope = true;
        }
        // Body: whole message only (no partial sections) for the read path.
        let mut body_name = String::new();
        if upper.contains("BODY.PEEK[]") {
            body = true;
            body_name = "BODY[]".to_owned();
        } else if upper.contains("BODY[]") {
            body = true;
            body_name = "BODY[]".to_owned();
        } else if upper.contains("RFC822.HEADER") {
            // Not a whole-message fetch; treat conservatively as the full body.
            body = true;
            body_name = "RFC822".to_owned();
        } else if upper.contains("RFC822") {
            body = true;
            body_name = "RFC822".to_owned();
        }
        let uid = by_uid || upper.contains("UID");
        FetchItems {
            uid,
            flags,
            internaldate,
            size,
            envelope,
            body,
            body_name,
        }
    }
}

/// An IMAP sequence set (`1`, `1:5`, `1,3:*`, `*`). `*` means the last message;
/// we treat it as "everything from the low bound onward" by using u32::MAX.
struct SequenceSet {
    ranges: Vec<(u32, u32)>,
}

impl SequenceSet {
    fn parse(input: &str) -> Option<Self> {
        let mut ranges = Vec::new();
        for part in input.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let (low, high) = match part.split_once(':') {
                Some((a, b)) => (parse_point(a)?, parse_point(b)?),
                None => {
                    let point = parse_point(part)?;
                    (point, point)
                }
            };
            ranges.push((low.min(high), low.max(high)));
        }
        if ranges.is_empty() {
            return None;
        }
        Some(SequenceSet { ranges })
    }

    fn contains(&self, value: u32) -> bool {
        self.ranges
            .iter()
            .any(|(low, high)| value >= *low && value <= *high)
    }
}

fn parse_point(token: &str) -> Option<u32> {
    let token = token.trim();
    if token == "*" {
        Some(u32::MAX)
    } else {
        token.parse::<u32>().ok()
    }
}

/// Format an IMAP ENVELOPE: (date subject from sender reply-to to cc bcc
/// in-reply-to message-id). Sender and reply-to mirror `from`.
fn format_envelope(envelope: &Envelope) -> String {
    let from = format_address_list(&envelope.from);
    format!(
        "({} {} {} {} {} {} {} {} {} {})",
        nstring(envelope.date.as_deref()),
        nstring(envelope.subject.as_deref()),
        from,
        from,
        from,
        format_address_list(&envelope.to),
        format_address_list(&envelope.cc),
        "NIL",
        "NIL",
        nstring(envelope.message_id.as_deref()),
    )
}

fn format_address_list(addresses: &[Address]) -> String {
    if addresses.is_empty() {
        return "NIL".to_owned();
    }
    let mut out = String::from("(");
    for address in addresses {
        let (mailbox, host) = match address.email.split_once('@') {
            Some((mailbox, host)) => (mailbox.to_owned(), host.to_owned()),
            None => (address.email.clone(), String::new()),
        };
        out.push_str(&format!(
            "({} NIL {} {})",
            nstring(address.name.as_deref()),
            quoted(&mailbox),
            quoted(&host),
        ));
    }
    out.push(')');
    out
}

/// A quoted IMAP string, or NIL for a missing value.
fn nstring(value: Option<&str>) -> String {
    match value {
        Some(value) => quoted(value),
        None => "NIL".to_owned(),
    }
}

/// A quoted IMAP string with `\` and `"` escaped. Any CR/LF is dropped, since
/// this server does not emit string literals for header values.
fn quoted(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '\\' | '"' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            '\r' | '\n' => escaped.push(' '),
            _ => escaped.push(ch),
        }
    }
    escaped.push('"');
    escaped
}

/// Split `tag rest-of-command`.
fn split_tag(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start();
    let (tag, rest) = line.split_once(' ')?;
    if tag.is_empty() {
        return None;
    }
    Some((tag, rest.trim_start()))
}

/// Split the first whitespace-delimited word from the rest.
fn split_word(input: &str) -> (&str, &str) {
    let input = input.trim_start();
    match input.split_once(' ') {
        Some((word, rest)) => (word, rest.trim_start()),
        None => (input, ""),
    }
}

/// Parse an astring: a `"quoted"` string (with `\` escapes) or a bare atom.
/// Returns the value and the remaining input.
fn parse_astring(input: &str) -> (Option<String>, &str) {
    let input = input.trim_start();
    if let Some(remainder) = input.strip_prefix('"') {
        let mut value = String::new();
        let mut chars = remainder.char_indices();
        while let Some((index, ch)) = chars.next() {
            match ch {
                '\\' => {
                    if let Some((_, escaped)) = chars.next() {
                        value.push(escaped);
                    }
                }
                '"' => {
                    let rest = &remainder[index + 1..];
                    return (Some(value), rest);
                }
                _ => value.push(ch),
            }
        }
        (None, "") // unterminated quote
    } else {
        match input.split_once(' ') {
            Some((atom, rest)) => (opt_atom(atom), rest),
            None => (opt_atom(input), ""),
        }
    }
}

fn opt_atom(atom: &str) -> Option<String> {
    if atom.is_empty() {
        None
    } else {
        Some(atom.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::tcp::OwnedReadHalf;
    use tokio::net::{TcpListener, TcpStream};

    use super::{
        Address, Envelope, Folder, MailStore, Mailbox, Message, StoreError, serve_imap_connection,
    };
    use crate::auth::Credentials;

    #[derive(Clone)]
    struct FakeStore;

    impl MailStore for FakeStore {
        async fn folders(&self) -> Result<Vec<Folder>, StoreError> {
            Ok(vec![
                Folder {
                    name: "INBOX".into(),
                },
                Folder {
                    name: "Sent".into(),
                },
            ])
        }

        async fn open(&self, folder: String) -> Result<Mailbox, StoreError> {
            if folder != "INBOX" {
                return Ok(Mailbox {
                    uid_validity: 1,
                    messages: vec![],
                });
            }
            Ok(Mailbox {
                uid_validity: 42,
                messages: vec![
                    Message {
                        uid: 101,
                        seen: true,
                        internal_date: Some("25-Dec-2026 10:00:00 +0000".into()),
                        size: 120,
                        envelope: Envelope {
                            subject: Some("Hello".into()),
                            from: vec![Address {
                                name: Some("Alice".into()),
                                email: "alice@example.com".into(),
                            }],
                            to: vec![Address {
                                name: None,
                                email: "me@example.com".into(),
                            }],
                            ..Default::default()
                        },
                    },
                    Message {
                        uid: 102,
                        seen: false,
                        internal_date: None,
                        size: 200,
                        envelope: Envelope {
                            subject: Some("Second".into()),
                            ..Default::default()
                        },
                    },
                ],
            })
        }

        async fn body(&self, _folder: String, uid: u32) -> Result<Vec<u8>, StoreError> {
            Ok(format!("Subject: msg {uid}\r\n\r\nBody of {uid}\r\n").into_bytes())
        }
    }

    async fn start() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let creds = Credentials::new("gw-user", "gw-pass");
            let _ = serve_imap_connection(stream, &creds, &FakeStore).await;
        });
        addr
    }

    async fn line(reader: &mut BufReader<OwnedReadHalf>) -> String {
        let mut buf = Vec::new();
        reader.read_until(b'\n', &mut buf).await.unwrap();
        String::from_utf8_lossy(&buf).into_owned()
    }

    /// Read untagged lines up to and including the line tagged `tag`.
    async fn until_tag(reader: &mut BufReader<OwnedReadHalf>, tag: &str) -> Vec<String> {
        let prefix = format!("{tag} ");
        let mut lines = Vec::new();
        loop {
            let next = line(reader).await;
            let done = next.starts_with(&prefix);
            lines.push(next);
            if done {
                return lines;
            }
        }
    }

    async fn login(
        reader: &mut BufReader<OwnedReadHalf>,
        write: &mut tokio::net::tcp::OwnedWriteHalf,
    ) {
        assert!(line(reader).await.starts_with("* OK [CAPABILITY"));
        write
            .write_all(b"a0 LOGIN \"gw-user\" \"gw-pass\"\r\n")
            .await
            .unwrap();
        assert!(
            until_tag(reader, "a0")
                .await
                .last()
                .unwrap()
                .starts_with("a0 OK")
        );
    }

    #[tokio::test]
    async fn capability_and_login() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        assert!(line(&mut reader).await.starts_with("* OK [CAPABILITY"));
        write.write_all(b"a1 CAPABILITY\r\n").await.unwrap();
        let resp = until_tag(&mut reader, "a1").await;
        assert!(resp.iter().any(|l| l.starts_with("* CAPABILITY IMAP4rev1")));
        assert!(resp.last().unwrap().starts_with("a1 OK"));
        write
            .write_all(b"a2 LOGIN \"gw-user\" \"gw-pass\"\r\n")
            .await
            .unwrap();
        assert!(
            until_tag(&mut reader, "a2")
                .await
                .last()
                .unwrap()
                .starts_with("a2 OK")
        );
    }

    #[tokio::test]
    async fn wrong_password_is_rejected() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        assert!(line(&mut reader).await.starts_with("* OK"));
        write
            .write_all(b"a1 LOGIN \"gw-user\" \"wrong\"\r\n")
            .await
            .unwrap();
        assert!(
            until_tag(&mut reader, "a1")
                .await
                .last()
                .unwrap()
                .starts_with("a1 NO")
        );
    }

    #[tokio::test]
    async fn commands_before_login_are_refused() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        assert!(line(&mut reader).await.starts_with("* OK"));
        write.write_all(b"a1 SELECT INBOX\r\n").await.unwrap();
        assert!(
            until_tag(&mut reader, "a1")
                .await
                .last()
                .unwrap()
                .starts_with("a1 NO")
        );
    }

    #[tokio::test]
    async fn list_select_search_and_fetch_metadata() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        login(&mut reader, &mut write).await;

        write.write_all(b"a1 LIST \"\" \"*\"\r\n").await.unwrap();
        let list = until_tag(&mut reader, "a1").await;
        assert!(
            list.iter().any(|l| l.contains("\"/\" \"INBOX\"")),
            "{list:?}"
        );
        assert!(list.iter().any(|l| l.contains("\"/\" \"Sent\"")));

        write.write_all(b"a2 SELECT INBOX\r\n").await.unwrap();
        let select = until_tag(&mut reader, "a2").await;
        assert!(
            select.iter().any(|l| l.starts_with("* 2 EXISTS")),
            "{select:?}"
        );
        assert!(select.iter().any(|l| l.contains("[UIDVALIDITY 42]")));
        assert!(select.last().unwrap().starts_with("a2 OK [READ-ONLY]"));

        write.write_all(b"a3 UID SEARCH ALL\r\n").await.unwrap();
        let search = until_tag(&mut reader, "a3").await;
        assert!(
            search.iter().any(|l| l.trim_end() == "* SEARCH 101 102"),
            "{search:?}"
        );

        write
            .write_all(b"a4 UID FETCH 101 (FLAGS RFC822.SIZE ENVELOPE)\r\n")
            .await
            .unwrap();
        let fetch = until_tag(&mut reader, "a4").await;
        let star = fetch
            .iter()
            .find(|l| l.starts_with("* 1 FETCH"))
            .expect("fetch line");
        assert!(star.contains("UID 101"), "{star}");
        assert!(star.contains("FLAGS (\\Seen)"), "{star}");
        assert!(star.contains("RFC822.SIZE 120"), "{star}");
        assert!(star.contains("ENVELOPE ("), "{star}");
        assert!(star.contains("\"Hello\""), "{star}");
        assert!(star.contains("\"alice\" \"example.com\""), "{star}");
        assert!(fetch.last().unwrap().starts_with("a4 OK"));
    }

    #[tokio::test]
    async fn body_fetch_carries_the_raw_message() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        login(&mut reader, &mut write).await;
        write.write_all(b"a1 SELECT INBOX\r\n").await.unwrap();
        let _ = until_tag(&mut reader, "a1").await;
        write
            .write_all(b"a2 UID FETCH 101 BODY.PEEK[]\r\n")
            .await
            .unwrap();
        // The body carries a literal, so read everything to EOF after logout.
        write.write_all(b"a3 LOGOUT\r\n").await.unwrap();
        let mut rest = String::new();
        reader.read_to_string(&mut rest).await.unwrap();
        assert!(rest.contains("BODY[] {"), "{rest}");
        assert!(rest.contains("Body of 101"), "{rest}");
        assert!(rest.contains("a2 OK"), "{rest}");
    }

    #[tokio::test]
    async fn store_is_refused_as_read_only() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        login(&mut reader, &mut write).await;
        write
            .write_all(b"a1 STORE 1 +FLAGS (\\Seen)\r\n")
            .await
            .unwrap();
        let resp = until_tag(&mut reader, "a1").await;
        assert!(resp.last().unwrap().contains("read-only"), "{resp:?}");
    }
}
