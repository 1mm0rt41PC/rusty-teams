//! A minimal IMAP server for the local mail gateway.
//!
//! It speaks enough of IMAP4rev1 for a normal mail client to browse, read and
//! prune the signed-in mailbox over loopback: `CAPABILITY`, `LOGIN`, `LIST`/`LSUB`,
//! `STATUS`, `SELECT`/`EXAMINE`, `SEARCH`, `FETCH`/`UID FETCH`, `CREATE`,
//! `STORE`/`UID STORE` (the `\Deleted` flag only), `EXPUNGE`/`UID EXPUNGE`,
//! `CLOSE`, `NOOP`, `LOGOUT`. `CREATE` makes a folder; `STORE \Deleted` + `EXPUNGE`
//! delete messages through the mailbox. Other mutations (`APPEND`, `DELETE`,
//! `RENAME`, `COPY`, ...) are refused, and the account token stays inside the app.
//!
//! The mailbox data comes from a [`MailStore`], implemented by the app against
//! the Outlook token. Command arguments are parsed line-based (quoted strings
//! and atoms); IMAP literals (`{n}`) are not accepted, which is enough for the
//! commands a client sends to read mail.

use std::fmt;
use std::future::Future;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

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

    /// Create a folder. The default refuses it (read-only); a store that supports
    /// it overrides this.
    fn create_folder(
        &self,
        name: String,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        async move {
            let _ = name;
            Err(StoreError::new("the gateway mailbox is read-only"))
        }
    }

    /// Counts for a folder without selecting it. The default opens it; a store
    /// with its own per-connection state should override to avoid side effects.
    fn status(&self, folder: String) -> impl Future<Output = Result<MailboxStatus, StoreError>> + Send {
        async move { self.open(folder).await.map(|mailbox| MailboxStatus::from_mailbox(&mailbox)) }
    }

    /// Delete one message (by its UID in the selected folder), for EXPUNGE. The
    /// default refuses it (read-only); a store that supports it overrides this.
    fn delete_message(
        &self,
        folder: String,
        uid: u32,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        async move {
            let _ = (folder, uid);
            Err(StoreError::new("the gateway mailbox is read-only"))
        }
    }

    /// Copy a message (UID in the selected folder) to the destination mailbox,
    /// leaving the original. The default refuses it (read-only).
    fn copy_message(
        &self,
        folder: String,
        uid: u32,
        destination: String,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        async move {
            let _ = (folder, uid, destination);
            Err(StoreError::new("the gateway mailbox is read-only"))
        }
    }

    /// Move a message (UID in the selected folder) to the destination mailbox. The
    /// default refuses it (read-only).
    fn move_message(
        &self,
        folder: String,
        uid: u32,
        destination: String,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        async move {
            let _ = (folder, uid, destination);
            Err(StoreError::new("the gateway mailbox is read-only"))
        }
    }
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
    /// IMAP LIST attributes for this mailbox, e.g. `\Sent`, `\Drafts`, `\Archive`,
    /// `\Junk`, `\Trash` (RFC 6154 special-use) and `\HasChildren` /
    /// `\HasNoChildren`. Empty defaults to `\HasNoChildren`.
    pub attributes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Mailbox {
    /// Stable across sessions as long as UIDs keep their meaning.
    pub uid_validity: u32,
    /// Messages ordered by UID ascending; the position (1-based) is the IMAP
    /// sequence number.
    pub messages: Vec<Message>,
}

/// Counts for a folder without opening it, for the IMAP `STATUS` command.
#[derive(Clone, Debug, Default)]
pub struct MailboxStatus {
    pub messages: u32,
    pub recent: u32,
    pub uid_next: u32,
    pub uid_validity: u32,
    pub unseen: u32,
}

impl MailboxStatus {
    pub fn from_mailbox(mailbox: &Mailbox) -> Self {
        let last_uid = mailbox.messages.iter().map(|m| m.uid).max().unwrap_or(0);
        MailboxStatus {
            messages: mailbox.messages.len() as u32,
            recent: 0,
            uid_next: last_uid + 1,
            uid_validity: mailbox.uid_validity,
            unseen: mailbox.messages.iter().filter(|m| !m.seen).count() as u32,
        }
    }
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
// No AUTH= mechanism is advertised, so clients use LOGIN (we do not implement SASL).
const CAPABILITY: &str = "IMAP4rev1 MOVE";

/// Longest command line accepted; bounds memory for a client that never sends a
/// newline. Generous for a FETCH set, far below anything a real client needs.
const MAX_COMMAND_LINE: usize = 64 * 1024;

/// Append text to a byte response. The response is bytes, not a `String`, so a
/// `BODY[]` literal can carry the raw (possibly non-UTF-8) MIME verbatim.
trait PushStr {
    fn push_str(&mut self, text: &str);
}

impl PushStr for Vec<u8> {
    fn push_str(&mut self, text: &str) {
        self.extend_from_slice(text.as_bytes());
    }
}

/// Serve one IMAP connection until the client logs out or disconnects. `stream`
/// must be a loopback connection; the caller enforces that.
pub async fn serve_imap_connection<IO, S>(
    stream: IO,
    credentials: &Credentials,
    store: &S,
) -> std::io::Result<()>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send,
    S: MailStore,
{
    let (read_half, mut write) = tokio::io::split(stream);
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
        if line.len() > MAX_COMMAND_LINE {
            write.write_all(b"* BAD command line too long\r\n").await?;
            write.flush().await?;
            continue;
        }
        let command = line.trim_end_matches(['\r', '\n']);
        let Some((tag, rest)) = split_tag(command) else {
            // A line with no tag is a protocol error we cannot attribute.
            write.write_all(b"* BAD missing command tag\r\n").await?;
            write.flush().await?;
            continue;
        };
        let mut response: Vec<u8> = Vec::new();
        let keep_open =
            handle_command(tag, rest, credentials, store, &mut session, &mut response).await;
        write.write_all(&response).await?;
        write.flush().await?;
        if !keep_open {
            return Ok(());
        }
    }
}

struct Session {
    authenticated: bool,
    selected: Option<(String, Mailbox)>,
    /// UIDs the client flagged `\Deleted` in the selected folder, removed on EXPUNGE.
    deleted: std::collections::HashSet<u32>,
}

impl Session {
    fn new() -> Self {
        Session {
            authenticated: false,
            selected: None,
            deleted: std::collections::HashSet::new(),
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
    out: &mut Vec<u8>,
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
            // CLOSE expunges flagged messages silently, then unselects.
            let _ = perform_expunge(store, session).await;
            session.selected = None;
            session.deleted.clear();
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
        "STORE" => {
            handle_store(tag, args, false, session, out);
            true
        }
        "EXPUNGE" => {
            handle_expunge(tag, store, session, out).await;
            true
        }
        "COPY" => {
            handle_copy(tag, args, false, store, session, out).await;
            true
        }
        "MOVE" => {
            handle_move(tag, args, false, store, session, out).await;
            true
        }
        "UID" => {
            let (sub, uid_args) = split_word(args);
            match sub.to_ascii_uppercase().as_str() {
                "FETCH" => handle_fetch(tag, uid_args, true, store, session, out).await,
                "SEARCH" => handle_search(tag, uid_args, true, session, out),
                "STORE" => handle_store(tag, uid_args, true, session, out),
                "EXPUNGE" => handle_expunge(tag, store, session, out).await,
                "COPY" => handle_copy(tag, uid_args, true, store, session, out).await,
                "MOVE" => handle_move(tag, uid_args, true, store, session, out).await,
                other => {
                    out.push_str(&format!("{tag} BAD UID {other} not supported\r\n"));
                }
            }
            true
        }
        "STATUS" => {
            handle_status(tag, args, store, out).await;
            true
        }
        "CREATE" => {
            handle_create(tag, args, store, out).await;
            true
        }
        // Anything else that would modify the mailbox, or that we don't implement.
        "APPEND" | "DELETE" | "RENAME" | "SUBSCRIBE" | "UNSUBSCRIBE" | "COPY" => {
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
    out: &mut Vec<u8>,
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

async fn handle_status<S: MailStore>(tag: &str, args: &str, store: &S, out: &mut Vec<u8>) {
    let (name, rest) = parse_astring(args.trim());
    let Some(name) = name else {
        out.push_str(&format!("{tag} BAD STATUS needs a mailbox name\r\n"));
        return;
    };
    // The requested items are in parentheses, e.g. (MESSAGES UIDNEXT UNSEEN).
    let items = rest
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .to_ascii_uppercase();
    let status = match store.status(name.clone()).await {
        Ok(status) => status,
        Err(error) => {
            out.push_str(&format!("{tag} NO {error}\r\n"));
            return;
        }
    };
    let mut parts: Vec<String> = Vec::new();
    for item in items.split_whitespace() {
        match item {
            "MESSAGES" => parts.push(format!("MESSAGES {}", status.messages)),
            "RECENT" => parts.push(format!("RECENT {}", status.recent)),
            "UIDNEXT" => parts.push(format!("UIDNEXT {}", status.uid_next)),
            "UIDVALIDITY" => parts.push(format!("UIDVALIDITY {}", status.uid_validity)),
            "UNSEEN" => parts.push(format!("UNSEEN {}", status.unseen)),
            _ => {}
        }
    }
    out.push_str(&format!(
        "* STATUS {} ({})\r\n",
        quoted(&name),
        parts.join(" ")
    ));
    out.push_str(&format!("{tag} OK STATUS completed\r\n"));
}

/// STORE / UID STORE: the gateway only tracks the `\Deleted` flag (for EXPUNGE);
/// other flag changes are accepted but not persisted (messages are read-only).
fn handle_store(tag: &str, args: &str, by_uid: bool, session: &mut Session, out: &mut Vec<u8>) {
    let Some((_, mailbox)) = session.selected.as_ref() else {
        out.push_str(&format!("{tag} NO no mailbox selected\r\n"));
        return;
    };
    let (set_str, rest) = split_word(args);
    let Some(set) = SequenceSet::parse(set_str) else {
        out.push_str(&format!("{tag} BAD cannot parse the message set\r\n"));
        return;
    };
    let (op, flags) = split_word(rest);
    let op = op.to_ascii_uppercase();
    let silent = op.ends_with(".SILENT");
    let touches_deleted = flags.to_ascii_uppercase().contains("\\DELETED");
    let removing = op.starts_with('-');
    let max_key = if by_uid {
        mailbox.messages.iter().map(|m| m.uid).max().unwrap_or(0)
    } else {
        mailbox.messages.len() as u32
    };
    // (seq, uid, seen) of the affected messages; owned so the mailbox borrow ends.
    let affected: Vec<(usize, u32, bool)> = mailbox
        .messages
        .iter()
        .enumerate()
        .filter(|(index, message)| {
            let key = if by_uid { message.uid } else { (index + 1) as u32 };
            set.contains(key, max_key)
        })
        .map(|(index, message)| (index + 1, message.uid, message.seen))
        .collect();

    if touches_deleted {
        for (_, uid, _) in &affected {
            if removing {
                session.deleted.remove(uid);
            } else {
                session.deleted.insert(*uid);
            }
        }
    }
    if !silent {
        for (seq, uid, seen) in &affected {
            let mut names: Vec<&str> = Vec::new();
            if *seen {
                names.push("\\Seen");
            }
            if session.deleted.contains(uid) {
                names.push("\\Deleted");
            }
            out.push_str(&format!("* {seq} FETCH (FLAGS ({}))\r\n", names.join(" ")));
        }
    }
    out.push_str(&format!("{tag} OK STORE completed\r\n"));
}

/// Delete the messages flagged `\Deleted` in the selected folder, through the
/// store, and return their sequence numbers (highest first) for EXPUNGE replies.
async fn perform_expunge<S: MailStore>(
    store: &S,
    session: &mut Session,
) -> Result<Vec<usize>, String> {
    let Some((folder, mailbox)) = session.selected.as_ref() else {
        return Ok(Vec::new());
    };
    let mut victims: Vec<(usize, u32)> = mailbox
        .messages
        .iter()
        .enumerate()
        .filter(|(_, message)| session.deleted.contains(&message.uid))
        .map(|(index, message)| (index + 1, message.uid))
        .collect();
    if victims.is_empty() {
        return Ok(Vec::new());
    }
    let folder = folder.clone();
    let uids: Vec<u32> = victims.iter().map(|(_, uid)| *uid).collect();
    for uid in &uids {
        store
            .delete_message(folder.clone(), *uid)
            .await
            .map_err(|error| error.to_string())?;
    }
    if let Some((_, mailbox)) = session.selected.as_mut() {
        mailbox.messages.retain(|message| !uids.contains(&message.uid));
    }
    for uid in &uids {
        session.deleted.remove(uid);
    }
    // Report highest sequence number first, so lower ones keep their numbers.
    victims.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(victims.into_iter().map(|(seq, _)| seq).collect())
}

async fn handle_expunge<S: MailStore>(
    tag: &str,
    store: &S,
    session: &mut Session,
    out: &mut Vec<u8>,
) {
    match perform_expunge(store, session).await {
        Ok(seqs) => {
            for seq in seqs {
                out.push_str(&format!("* {seq} EXPUNGE\r\n"));
            }
            out.push_str(&format!("{tag} OK EXPUNGE completed\r\n"));
        }
        Err(error) => out.push_str(&format!("{tag} NO {error}\r\n")),
    }
}

/// The (sequence, uid) pairs a COPY/MOVE set resolves to, and the destination.
fn copy_move_targets(
    args: &str,
    by_uid: bool,
    session: &Session,
) -> Result<(Vec<(usize, u32)>, String), String> {
    let Some((_, mailbox)) = session.selected.as_ref() else {
        return Err("no mailbox selected".to_owned());
    };
    let (set_str, dest_arg) = split_word(args);
    let Some(set) = SequenceSet::parse(set_str) else {
        return Err("cannot parse the message set".to_owned());
    };
    let Some(dest) = parse_astring(dest_arg.trim()).0 else {
        return Err("a destination mailbox is required".to_owned());
    };
    let max_key = if by_uid {
        mailbox.messages.iter().map(|m| m.uid).max().unwrap_or(0)
    } else {
        mailbox.messages.len() as u32
    };
    let targets: Vec<(usize, u32)> = mailbox
        .messages
        .iter()
        .enumerate()
        .filter(|(index, message)| {
            let key = if by_uid { message.uid } else { (index + 1) as u32 };
            set.contains(key, max_key)
        })
        .map(|(index, message)| (index + 1, message.uid))
        .collect();
    Ok((targets, dest))
}

async fn handle_copy<S: MailStore>(
    tag: &str,
    args: &str,
    by_uid: bool,
    store: &S,
    session: &mut Session,
    out: &mut Vec<u8>,
) {
    let (targets, dest) = match copy_move_targets(args, by_uid, session) {
        Ok(found) => found,
        Err(error) => {
            out.push_str(&format!("{tag} NO {error}\r\n"));
            return;
        }
    };
    let folder = session.selected.as_ref().map(|(f, _)| f.clone()).unwrap_or_default();
    for (_, uid) in &targets {
        if let Err(error) = store.copy_message(folder.clone(), *uid, dest.clone()).await {
            out.push_str(&format!("{tag} NO {error}\r\n"));
            return;
        }
    }
    out.push_str(&format!("{tag} OK COPY completed\r\n"));
}

async fn handle_move<S: MailStore>(
    tag: &str,
    args: &str,
    by_uid: bool,
    store: &S,
    session: &mut Session,
    out: &mut Vec<u8>,
) {
    let (mut targets, dest) = match copy_move_targets(args, by_uid, session) {
        Ok(found) => found,
        Err(error) => {
            out.push_str(&format!("{tag} NO {error}\r\n"));
            return;
        }
    };
    let folder = session.selected.as_ref().map(|(f, _)| f.clone()).unwrap_or_default();
    let uids: Vec<u32> = targets.iter().map(|(_, uid)| *uid).collect();
    for uid in &uids {
        if let Err(error) = store.move_message(folder.clone(), *uid, dest.clone()).await {
            out.push_str(&format!("{tag} NO {error}\r\n"));
            return;
        }
    }
    // The moved messages leave the source: drop them and report EXPUNGE, high first.
    if let Some((_, mailbox)) = session.selected.as_mut() {
        mailbox.messages.retain(|message| !uids.contains(&message.uid));
    }
    for uid in &uids {
        session.deleted.remove(uid);
    }
    targets.sort_by(|a, b| b.0.cmp(&a.0));
    for (seq, _) in targets {
        out.push_str(&format!("* {seq} EXPUNGE\r\n"));
    }
    out.push_str(&format!("{tag} OK MOVE completed\r\n"));
}

async fn handle_create<S: MailStore>(tag: &str, args: &str, store: &S, out: &mut Vec<u8>) {
    let Some(name) = parse_astring(args.trim()).0 else {
        out.push_str(&format!("{tag} BAD CREATE needs a mailbox name\r\n"));
        return;
    };
    match store.create_folder(name).await {
        Ok(()) => out.push_str(&format!("{tag} OK CREATE completed\r\n")),
        Err(error) => out.push_str(&format!("{tag} NO {error}\r\n")),
    }
}

async fn handle_list<S: MailStore>(tag: &str, word: &str, store: &S, out: &mut Vec<u8>) {
    match store.folders().await {
        Ok(folders) => {
            for folder in &folders {
                let attributes = if folder.attributes.is_empty() {
                    "\\HasNoChildren".to_owned()
                } else {
                    folder.attributes.join(" ")
                };
                out.push_str(&format!(
                    "* {word} ({attributes}) \"/\" {}\r\n",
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
    out: &mut Vec<u8>,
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
            // SELECT opens read-write so a client may delete (STORE \Deleted +
            // EXPUNGE); EXAMINE stays read-only. Only \Deleted persists.
            let writable = word.eq_ignore_ascii_case("SELECT");
            out.push_str(&format!("* {exists} EXISTS\r\n"));
            out.push_str("* 0 RECENT\r\n");
            out.push_str("* FLAGS (\\Seen \\Deleted)\r\n");
            if writable {
                out.push_str("* OK [PERMANENTFLAGS (\\Deleted)] limited writes\r\n");
            } else {
                out.push_str("* OK [PERMANENTFLAGS ()] read-only\r\n");
            }
            out.push_str(&format!("* OK [UIDVALIDITY {uid_validity}] validity\r\n"));
            out.push_str(&format!("* OK [UIDNEXT {uid_next}] next uid\r\n"));
            let access = if writable { "READ-WRITE" } else { "READ-ONLY" };
            out.push_str(&format!("{tag} OK [{access}] {word} completed\r\n"));
            session.deleted.clear();
            session.selected = Some((name, mailbox));
        }
        Err(error) => out.push_str(&format!("{tag} NO {error}\r\n")),
    }
}

fn handle_search(tag: &str, args: &str, by_uid: bool, session: &mut Session, out: &mut Vec<u8>) {
    let Some((_, mailbox)) = &session.selected else {
        out.push_str(&format!("{tag} NO no mailbox selected\r\n"));
        return;
    };
    let upper = args.to_ascii_uppercase();
    let tokens: Vec<&str> = upper.split_whitespace().collect();
    // The gateway is read-only and never deletes, so UNDELETED and NOT DELETED
    // cover the whole mailbox (clients send UID SEARCH UNDELETED to list it). We
    // answer the criteria a sync actually uses; DELETED/RECENT/NEW are empty here,
    // SEEN/UNSEEN come from the flag. Anything else returns the whole mailbox
    // rather than a NO, so an unfamiliar client is not left unable to sync.
    let predicate: fn(&Message) -> bool = match tokens.as_slice() {
        [] => |_| true,
        ["DELETED"] | ["RECENT"] | ["NEW"] => |_| false,
        ["UNSEEN"] => |message| !message.seen,
        ["SEEN"] => |message| message.seen,
        ["NOT", "DELETED"] => |_| true,
        other if other.iter().all(|token| *token == "ALL" || *token == "UNDELETED") => |_| true,
        _ => |_| true,
    };
    let ids: Vec<String> = mailbox
        .messages
        .iter()
        .enumerate()
        .filter(|(_, message)| predicate(message))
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
    out: &mut Vec<u8>,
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

    // The highest key in use, so a `*` bound resolves to the last message/UID.
    let max_key = if by_uid {
        mailbox.messages.iter().map(|m| m.uid).max().unwrap_or(0)
    } else {
        mailbox.messages.len() as u32
    };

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
            set.contains(key, max_key)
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
            // A valid date-time is required; fall back when the store has none.
            let date = message
                .internal_date
                .clone()
                .unwrap_or_else(|| "01-Jan-1970 00:00:00 +0000".to_owned());
            parts.push(format!("INTERNALDATE {}", quoted(&date)));
        }
        if items.size {
            parts.push(format!("RFC822.SIZE {}", message.size));
        }
        if items.envelope {
            parts.push(format!("ENVELOPE {}", format_envelope(&message.envelope)));
        }
        // A body or header-fields fetch needs the raw MIME, fetched once.
        let raw = if items.body || items.header_fields.is_some() {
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
        let mut wrote = !parts.is_empty();
        // Header fields (how many clients list a mailbox): a literal of the chosen
        // headers extracted from the raw MIME.
        if let Some(fields) = &items.header_fields {
            let data = extract_header_fields(raw.as_deref().unwrap_or(&[]), fields);
            if wrote {
                out.push(b' ');
            }
            wrote = true;
            out.push_str(&format!("{} {{{}}}\r\n", items.header_fields_name, data.len()));
            out.extend_from_slice(&data);
        }
        if items.body
            && let Some(bytes) = &raw
        {
            if wrote {
                out.push(b' ');
            }
            // The literal length is the exact octet count, and the bytes are
            // written verbatim (never through a String), so non-UTF-8 MIME stays
            // byte-identical and the stream frames correctly.
            out.push_str(&format!("{} {{{}}}\r\n", items.body_name, bytes.len()));
            out.extend_from_slice(bytes);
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
    /// Requested header field names (upper-cased), from BODY[HEADER.FIELDS (...)].
    /// Many clients list a mailbox this way instead of with ENVELOPE.
    header_fields: Option<Vec<String>>,
    /// The response section name for the header fields, e.g.
    /// `BODY[HEADER.FIELDS (SUBJECT FROM DATE)]` (never `.PEEK`).
    header_fields_name: String,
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
        // FULL's body item is BODYSTRUCTURE, which we do not produce, so it is
        // not treated as a body fetch here.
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
        // RFC822.SIZE and RFC822.HEADER are NOT whole-body fetches and must not
        // trigger a body download (that was a bug: a metadata sync pulling every
        // message). Only `BODY[]`, `BODY.PEEK[]` and a bare `RFC822` do.
        let mut body_name = String::new();
        if upper.contains("BODY.PEEK[]") || upper.contains("BODY[]") {
            body = true;
            body_name = "BODY[]".to_owned();
        } else if whole_rfc822(&upper) {
            body = true;
            body_name = "RFC822".to_owned();
        }
        let (header_fields, header_fields_name) = match parse_header_fields(items) {
            Some((fields, name)) => (Some(fields), name),
            None => (None, String::new()),
        };
        let uid = by_uid || upper.contains("UID");
        FetchItems {
            uid,
            flags,
            internaldate,
            size,
            envelope,
            body,
            body_name,
            header_fields,
            header_fields_name,
        }
    }
}

/// Parse `BODY[HEADER.FIELDS (f1 f2 ...)]` or its `.PEEK` form out of a FETCH item
/// list. Returns the upper-cased field names and the response section name (always
/// without `.PEEK`, as IMAP requires).
fn parse_header_fields(items: &str) -> Option<(Vec<String>, String)> {
    let upper = items.to_ascii_uppercase();
    let markers = ["BODY.PEEK[HEADER.FIELDS (", "BODY[HEADER.FIELDS ("];
    let (start, marker) = markers
        .iter()
        .find_map(|marker| upper.find(marker).map(|index| (index, marker)))?;
    let fields_start = start + marker.len();
    let rest = items.get(fields_start..)?;
    let close = rest.find(')')?;
    let fields: Vec<String> = rest[..close]
        .split_whitespace()
        .map(|field| field.to_ascii_uppercase())
        .collect();
    if fields.is_empty() {
        return None;
    }
    let name = format!("BODY[HEADER.FIELDS ({})]", fields.join(" "));
    Some((fields, name))
}

/// Pull the requested header fields out of a raw MIME message, in the order they
/// appear, folded continuation lines kept, terminated by a blank line - the body
/// of a `BODY[HEADER.FIELDS (...)]` response.
fn extract_header_fields(raw: &[u8], fields: &[String]) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    let header_block = text
        .split_once("\r\n\r\n")
        .or_else(|| text.split_once("\n\n"))
        .map(|(head, _)| head)
        .unwrap_or(&text);
    let mut out = String::new();
    let mut lines = header_block.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(colon) = line.find(':') else {
            continue;
        };
        let name = line[..colon].trim().to_ascii_uppercase();
        let mut field = line.to_owned();
        while let Some(next) = lines.peek() {
            if next.starts_with(' ') || next.starts_with('\t') {
                field.push_str("\r\n");
                field.push_str(next);
                lines.next();
            } else {
                break;
            }
        }
        if fields.iter().any(|wanted| wanted == &name) {
            out.push_str(&field);
            out.push_str("\r\n");
        }
    }
    out.push_str("\r\n");
    out.into_bytes()
}

/// True when the FETCH items contain a bare `RFC822` whole-body request, as
/// opposed to `RFC822.SIZE` / `RFC822.HEADER` / `RFC822.TEXT` (an `RFC822` not
/// immediately followed by `.`).
fn whole_rfc822(upper: &str) -> bool {
    let bytes = upper.as_bytes();
    let mut from = 0;
    while let Some(pos) = upper[from..].find("RFC822") {
        let end = from + pos + "RFC822".len();
        if bytes.get(end) != Some(&b'.') {
            return true;
        }
        from = end;
    }
    false
}

/// An IMAP sequence set (`1`, `1:5`, `1,3:*`, `*`). A `*` bound is stored as
/// u32::MAX and resolved to the mailbox's highest key by [`SequenceSet::contains`].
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

    /// `max` is the mailbox's highest key, substituted for any `*` bound so a
    /// bare `*` means the last message (not u32::MAX, which matches nothing).
    fn contains(&self, value: u32, max: u32) -> bool {
        self.ranges.iter().any(|(low, high)| {
            let low = if *low == u32::MAX { max } else { *low };
            let high = if *high == u32::MAX { max } else { *high };
            value >= low && value <= high
        })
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
        Address, Envelope, Folder, MailStore, Mailbox, Message, StoreError, extract_header_fields,
        parse_header_fields, serve_imap_connection,
    };
    use crate::auth::Credentials;

    #[derive(Clone)]
    struct FakeStore;

    impl MailStore for FakeStore {
        async fn folders(&self) -> Result<Vec<Folder>, StoreError> {
            Ok(vec![
                Folder {
                    name: "INBOX".into(),
                    attributes: Vec::new(),
                },
                Folder {
                    name: "Sent".into(),
                    attributes: vec!["\\Sent".into()],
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
            // Include a non-UTF-8 byte (0xE9, Latin-1 'é') to prove the body is
            // delivered verbatim, not funneled through a String.
            let mut bytes = format!("Subject: msg {uid}\r\n\r\nBody of {uid} ").into_bytes();
            bytes.push(0xE9);
            bytes.extend_from_slice(b"\r\n");
            Ok(bytes)
        }

        async fn create_folder(&self, _name: String) -> Result<(), StoreError> {
            Ok(())
        }

        async fn delete_message(&self, _folder: String, _uid: u32) -> Result<(), StoreError> {
            Ok(())
        }

        async fn copy_message(
            &self,
            _folder: String,
            _uid: u32,
            _destination: String,
        ) -> Result<(), StoreError> {
            Ok(())
        }

        async fn move_message(
            &self,
            _folder: String,
            _uid: u32,
            _destination: String,
        ) -> Result<(), StoreError> {
            Ok(())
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
        assert!(select.last().unwrap().starts_with("a2 OK [READ-WRITE]"));

        write.write_all(b"a3 UID SEARCH ALL\r\n").await.unwrap();
        let search = until_tag(&mut reader, "a3").await;
        assert!(
            search.iter().any(|l| l.trim_end() == "* SEARCH 101 102"),
            "{search:?}"
        );

        // A client lists the mailbox with UID SEARCH UNDELETED; the read-only
        // gateway never deletes, so it returns every message.
        write
            .write_all(b"a3b UID SEARCH UNDELETED\r\n")
            .await
            .unwrap();
        let undeleted = until_tag(&mut reader, "a3b").await;
        assert!(
            undeleted.iter().any(|l| l.trim_end() == "* SEARCH 101 102"),
            "{undeleted:?}"
        );
        assert!(undeleted.last().unwrap().starts_with("a3b OK SEARCH"));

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
    async fn body_fetch_is_byte_identical_including_non_utf8() {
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
        // The body carries a raw literal, so read raw bytes to EOF after logout.
        write.write_all(b"a3 LOGOUT\r\n").await.unwrap();
        let mut raw = Vec::new();
        reader.read_to_end(&mut raw).await.unwrap();

        // Find `BODY[] {N}\r\n` and check the N following octets are the exact body.
        let marker = b"BODY[] {";
        let start = raw
            .windows(marker.len())
            .position(|w| w == marker)
            .expect("BODY[] literal");
        let num_start = start + marker.len();
        let num_end = num_start + raw[num_start..].iter().position(|&b| b == b'}').unwrap();
        let declared: usize = std::str::from_utf8(&raw[num_start..num_end])
            .unwrap()
            .parse()
            .unwrap();
        let body_start = num_end + 3; // "}\r\n"
        let expected = FakeStore.body(String::new(), 101).await.unwrap();
        assert_eq!(
            declared,
            expected.len(),
            "literal count must be exact octets"
        );
        assert_eq!(&raw[body_start..body_start + declared], &expected[..]);
        assert!(
            expected.contains(&0xE9),
            "fixture should carry a non-UTF-8 byte"
        );
    }

    #[tokio::test]
    async fn rfc822_size_does_not_download_the_body() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        login(&mut reader, &mut write).await;
        write.write_all(b"a1 SELECT INBOX\r\n").await.unwrap();
        let _ = until_tag(&mut reader, "a1").await;
        write
            .write_all(b"a2 UID FETCH 1:* (FLAGS RFC822.SIZE)\r\n")
            .await
            .unwrap();
        let resp = until_tag(&mut reader, "a2").await;
        assert!(resp.iter().any(|l| l.contains("RFC822.SIZE")), "{resp:?}");
        assert!(
            !resp.iter().any(|l| l.contains("BODY[")),
            "a metadata sync must not pull the body: {resp:?}"
        );
    }

    #[tokio::test]
    async fn star_resolves_to_the_last_message() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        login(&mut reader, &mut write).await;
        write.write_all(b"a1 SELECT INBOX\r\n").await.unwrap();
        let _ = until_tag(&mut reader, "a1").await;
        write.write_all(b"a2 UID FETCH * (UID)\r\n").await.unwrap();
        let resp = until_tag(&mut reader, "a2").await;
        // The last message has UID 102; a bare `*` must select it (not nothing).
        assert!(resp.iter().any(|l| l.contains("UID 102")), "{resp:?}");
        assert!(resp.last().unwrap().starts_with("a2 OK"));
    }

    #[tokio::test]
    async fn rename_is_refused_as_read_only() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        login(&mut reader, &mut write).await;
        write.write_all(b"a1 RENAME Sent Archive\r\n").await.unwrap();
        let resp = until_tag(&mut reader, "a1").await;
        assert!(resp.last().unwrap().contains("read-only"), "{resp:?}");
    }

    #[tokio::test]
    async fn store_deleted_then_expunge_removes_the_message() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        login(&mut reader, &mut write).await;
        write.write_all(b"a1 SELECT INBOX\r\n").await.unwrap();
        until_tag(&mut reader, "a1").await;
        // Flag the first message (UID 101) deleted, then expunge it.
        write
            .write_all(b"a2 UID STORE 101 +FLAGS (\\Deleted)\r\n")
            .await
            .unwrap();
        let store = until_tag(&mut reader, "a2").await;
        assert!(store.last().unwrap().starts_with("a2 OK"), "{store:?}");
        write.write_all(b"a3 EXPUNGE\r\n").await.unwrap();
        let expunge = until_tag(&mut reader, "a3").await;
        assert!(
            expunge.iter().any(|l| l.trim_end() == "* 1 EXPUNGE"),
            "{expunge:?}"
        );
        assert!(expunge.last().unwrap().starts_with("a3 OK EXPUNGE"), "{expunge:?}");
    }

    #[tokio::test]
    async fn uid_move_reports_expunge() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        login(&mut reader, &mut write).await;
        write.write_all(b"a1 SELECT INBOX\r\n").await.unwrap();
        until_tag(&mut reader, "a1").await;
        write
            .write_all(b"a2 UID MOVE 101 \"Archive\"\r\n")
            .await
            .unwrap();
        let resp = until_tag(&mut reader, "a2").await;
        assert!(resp.iter().any(|l| l.trim_end() == "* 1 EXPUNGE"), "{resp:?}");
        assert!(resp.last().unwrap().starts_with("a2 OK MOVE"), "{resp:?}");
    }

    #[tokio::test]
    async fn create_makes_a_folder() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        login(&mut reader, &mut write).await;
        write.write_all(b"a1 CREATE \"Projects\"\r\n").await.unwrap();
        let resp = until_tag(&mut reader, "a1").await;
        assert!(
            resp.last().unwrap().starts_with("a1 OK CREATE"),
            "{resp:?}"
        );
    }

    #[tokio::test]
    async fn status_reports_counts_without_selecting() {
        let addr = start().await;
        let (read_half, mut write) = TcpStream::connect(addr).await.unwrap().into_split();
        let mut reader = BufReader::new(read_half);
        login(&mut reader, &mut write).await;
        write
            .write_all(b"a1 STATUS \"INBOX\" (MESSAGES UIDNEXT UIDVALIDITY UNSEEN)\r\n")
            .await
            .unwrap();
        let resp = until_tag(&mut reader, "a1").await;
        assert!(
            resp.iter().any(|l| l.contains("* STATUS") && l.contains("MESSAGES 2")),
            "{resp:?}"
        );
        assert!(resp.last().unwrap().starts_with("a1 OK STATUS"), "{resp:?}");
    }

    #[test]
    fn header_fields_are_parsed_and_extracted() {
        let (fields, name) =
            parse_header_fields("UID FLAGS BODY.PEEK[HEADER.FIELDS (Subject From Date)]").unwrap();
        assert_eq!(fields, ["SUBJECT", "FROM", "DATE"]);
        // The response section drops .PEEK, as IMAP requires.
        assert_eq!(name, "BODY[HEADER.FIELDS (SUBJECT FROM DATE)]");

        let raw = b"Subject: Hi there\r\n\
                    From: a@example.com\r\n\
                    To: b@example.com\r\n\
                    Date: Mon, 1 Jan 2026 00:00:00 +0000\r\n\
                    \r\n\
                    the body";
        let text = String::from_utf8(extract_header_fields(raw, &fields)).unwrap();
        assert!(text.contains("Subject: Hi there\r\n"), "{text:?}");
        assert!(text.contains("From: a@example.com\r\n"), "{text:?}");
        assert!(text.contains("Date: Mon, 1 Jan 2026"), "{text:?}");
        // A field the client did not ask for, and the body, are left out.
        assert!(!text.contains("To: b@example.com"), "{text:?}");
        assert!(!text.contains("the body"), "{text:?}");
        assert!(text.ends_with("\r\n\r\n"), "{text:?}");
    }
}
