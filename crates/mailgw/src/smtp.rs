use std::future::Future;
use std::net::SocketAddr;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use crate::tls::TlsConfig;
use tokio::sync::oneshot;

use crate::auth::Credentials;
use crate::outgoing::{self, OutgoingMail};

/// How the host app sends a parsed message through the user's mailbox.
pub trait MailSender: Clone + Send + Sync + 'static {
    fn send(&self, mail: OutgoingMail) -> impl Future<Output = Result<(), SendError>> + Send;
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SendError(pub String);

impl SendError {
    pub fn new(message: impl Into<String>) -> Self {
        SendError(message.into())
    }
}

/// The largest message we accept, headers and all (~34 MiB, the Outlook inline
/// attachment ceiling). Keeps a client from streaming forever into memory.
const MAX_MESSAGE_BYTES: usize = 34 * 1024 * 1024;
/// A command line is tiny; a data line can be long but still bounded.
const MAX_COMMAND_LINE: usize = 4 * 1024;
const MAX_DATA_LINE: usize = 1024 * 1024;

/// A running gateway. Dropping it (or calling [`GatewayHandle::shutdown`]) stops
/// accepting new connections; in-flight ones finish on their own.
pub struct GatewayHandle {
    shutdown: Option<oneshot::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl GatewayHandle {
    /// Stop the server and wait for its accept loop to end, which drops the
    /// listener and releases the port. Await this before rebinding the same port
    /// (e.g. on a config change) to avoid a spurious "address in use".
    pub async fn shutdown(mut self) {
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for GatewayHandle {
    fn drop(&mut self) {
        // Dropped without an awaited shutdown: signal, then abort so the listener
        // is released promptly.
        if let Some(sender) = self.shutdown.take() {
            let _ = sender.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Bind `addr` and start serving SMTP in the background, returning a handle that
/// stops it when dropped. `addr` must be loopback — the caller enforces that.
/// Must be called from within a Tokio runtime. A bind failure (e.g. the port is
/// taken) is returned so the caller can report it.
pub async fn start<S: MailSender>(
    addr: SocketAddr,
    credentials: Credentials,
    sender: S,
    tls: Option<TlsConfig>,
) -> std::io::Result<GatewayHandle> {
    let listener = TcpListener::bind(addr).await?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(accept_loop(listener, credentials, sender, tls, shutdown_rx));
    Ok(GatewayHandle {
        shutdown: Some(shutdown_tx),
        task: Some(task),
    })
}

async fn accept_loop<S: MailSender>(
    listener: TcpListener,
    credentials: Credentials,
    sender: S,
    tls: Option<TlsConfig>,
    mut shutdown: oneshot::Receiver<()>,
) {
    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
    loop {
        tokio::select! {
            _ = &mut shutdown => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nodelay(true);
                    let credentials = credentials.clone();
                    let sender = sender.clone();
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let result = match acceptor {
                            Some(acceptor) => match acceptor.accept(stream).await {
                                Ok(stream) => serve_connection(stream, &credentials, &sender).await,
                                Err(error) => {
                                    log::debug!("mailgw: smtp tls handshake failed: {error}");
                                    return;
                                }
                            },
                            None => serve_connection(stream, &credentials, &sender).await,
                        };
                        if let Err(error) = result {
                            log::debug!("mailgw: smtp connection ended: {error}");
                        }
                    });
                }
                Err(error) => {
                    log::warn!("mailgw: smtp accept failed: {error}");
                    return;
                }
            },
        }
    }
}

/// Bind `addr` and start serving read-only IMAP in the background, returning a
/// handle that stops it when dropped. Like [`start`] but for the IMAP side;
/// `addr` must be loopback and this must run within a Tokio runtime.
pub async fn start_imap<S: crate::imap::MailStore>(
    addr: SocketAddr,
    credentials: Credentials,
    store: S,
    tls: Option<TlsConfig>,
) -> std::io::Result<GatewayHandle> {
    let listener = TcpListener::bind(addr).await?;
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tokio::spawn(imap_accept_loop(listener, credentials, store, tls, shutdown_rx));
    Ok(GatewayHandle {
        shutdown: Some(shutdown_tx),
        task: Some(task),
    })
}

async fn imap_accept_loop<S: crate::imap::MailStore>(
    listener: TcpListener,
    credentials: Credentials,
    store: S,
    tls: Option<TlsConfig>,
    mut shutdown: oneshot::Receiver<()>,
) {
    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
    loop {
        tokio::select! {
            _ = &mut shutdown => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _peer)) => {
                    let _ = stream.set_nodelay(true);
                    let credentials = credentials.clone();
                    let store = store.clone();
                    let acceptor = acceptor.clone();
                    tokio::spawn(async move {
                        let result = match acceptor {
                            Some(acceptor) => match acceptor.accept(stream).await {
                                Ok(stream) => {
                                    crate::imap::serve_imap_connection(stream, &credentials, &store)
                                        .await
                                }
                                Err(error) => {
                                    log::debug!("mailgw: imap tls handshake failed: {error}");
                                    return;
                                }
                            },
                            None => {
                                crate::imap::serve_imap_connection(stream, &credentials, &store).await
                            }
                        };
                        if let Err(error) = result {
                            log::debug!("mailgw: imap connection ended: {error}");
                        }
                    });
                }
                Err(error) => {
                    log::warn!("mailgw: imap accept failed: {error}");
                    return;
                }
            },
        }
    }
}

#[derive(Default)]
struct Session {
    authenticated: bool,
    from: Option<String>,
    recipients: Vec<String>,
}

impl Session {
    fn reset(&mut self) {
        self.from = None;
        self.recipients.clear();
    }
}

/// Drive one SMTP session to completion. Returns `Ok(())` on a clean QUIT or
/// client disconnect; `Err` only on an I/O failure.
pub async fn serve_connection<IO, S>(
    stream: IO,
    credentials: &Credentials,
    sender: &S,
) -> std::io::Result<()>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send,
    S: MailSender,
{
    let (read_half, mut write) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);

    write.write_all(b"220 rusty-teams ESMTP ready\r\n").await?;
    write.flush().await?;

    let mut session = Session::default();

    loop {
        let Some(line) = read_line(&mut reader, MAX_COMMAND_LINE).await? else {
            return Ok(()); // client disconnected
        };
        let (verb, rest) = split_command(&line);
        let verb = verb.to_ascii_uppercase();

        match verb.as_str() {
            "EHLO" => {
                write
                    .write_all(
                        b"250-rusty-teams\r\n\
                          250-AUTH LOGIN PLAIN\r\n\
                          250-8BITMIME\r\n\
                          250 SIZE 35651584\r\n",
                    )
                    .await?;
            }
            "HELO" => write.write_all(b"250 rusty-teams\r\n").await?,
            "AUTH" => {
                handle_auth(&mut reader, &mut write, &mut session, credentials, rest).await?;
            }
            "MAIL" => {
                if !session.authenticated {
                    write
                        .write_all(b"530 5.7.0 Authentication required\r\n")
                        .await?;
                } else {
                    session.reset();
                    session.from = Some(angle_address(rest).unwrap_or_default());
                    write.write_all(b"250 2.1.0 Ok\r\n").await?;
                }
            }
            "RCPT" => {
                if !session.authenticated {
                    write
                        .write_all(b"530 5.7.0 Authentication required\r\n")
                        .await?;
                } else if session.from.is_none() {
                    write.write_all(b"503 5.5.1 MAIL first\r\n").await?;
                } else {
                    match angle_address(rest) {
                        Some(address) if !address.is_empty() => {
                            session.recipients.push(address);
                            write.write_all(b"250 2.1.5 Ok\r\n").await?;
                        }
                        _ => {
                            write.write_all(b"501 5.1.3 Bad recipient\r\n").await?;
                        }
                    }
                }
            }
            "DATA" => {
                if !session.authenticated {
                    write
                        .write_all(b"530 5.7.0 Authentication required\r\n")
                        .await?;
                } else if session.recipients.is_empty() {
                    write.write_all(b"503 5.5.1 RCPT first\r\n").await?;
                } else {
                    write
                        .write_all(b"354 End data with <CR><LF>.<CR><LF>\r\n")
                        .await?;
                    write.flush().await?;
                    match read_data(&mut reader).await? {
                        Some(body) => {
                            let response = deliver(sender, &body, &session.recipients).await;
                            write.write_all(response.as_bytes()).await?;
                        }
                        None => {
                            write.write_all(b"552 5.3.4 Message too large\r\n").await?;
                        }
                    }
                    session.reset();
                }
            }
            "RSET" => {
                session.reset();
                write.write_all(b"250 2.0.0 Ok\r\n").await?;
            }
            "NOOP" => write.write_all(b"250 2.0.0 Ok\r\n").await?,
            "VRFY" => write.write_all(b"252 2.5.2 Cannot verify\r\n").await?,
            "QUIT" => {
                write.write_all(b"221 2.0.0 Bye\r\n").await?;
                write.flush().await?;
                return Ok(());
            }
            "" => write.write_all(b"500 5.5.2 Empty command\r\n").await?,
            _ => {
                write
                    .write_all(b"500 5.5.2 Command unrecognized\r\n")
                    .await?;
            }
        }
        write.flush().await?;
    }
}

async fn deliver<S: MailSender>(sender: &S, body: &[u8], recipients: &[String]) -> String {
    let mail = match outgoing::parse(body, recipients) {
        Ok(mail) => mail,
        Err(error) => return format!("554 5.6.0 {error}\r\n"),
    };
    match sender.send(mail).await {
        Ok(()) => "250 2.0.0 Ok: queued\r\n".to_owned(),
        Err(error) => format!("554 5.0.0 Send failed: {}\r\n", one_line(&error.0)),
    }
}

async fn handle_auth<R, W>(
    reader: &mut BufReader<R>,
    write: &mut W,
    session: &mut Session,
    credentials: &Credentials,
    rest: &str,
) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let (mechanism, argument) = split_command(rest);
    let outcome = match mechanism.to_ascii_uppercase().as_str() {
        "PLAIN" => {
            let token = if argument.is_empty() {
                write.write_all(b"334 \r\n").await?;
                write.flush().await?;
                match read_line(reader, MAX_COMMAND_LINE).await? {
                    Some(line) => line,
                    None => return Ok(()),
                }
            } else {
                argument.to_owned()
            };
            verify_plain(credentials, &token)
        }
        "LOGIN" => {
            write.write_all(b"334 VXNlcm5hbWU6\r\n").await?; // base64("Username:")
            write.flush().await?;
            let Some(username) = read_line(reader, MAX_COMMAND_LINE).await? else {
                return Ok(());
            };
            write.write_all(b"334 UGFzc3dvcmQ6\r\n").await?; // base64("Password:")
            write.flush().await?;
            let Some(password) = read_line(reader, MAX_COMMAND_LINE).await? else {
                return Ok(());
            };
            match (decode(&username), decode(&password)) {
                (Some(user), Some(pass)) => credentials.matches(&user, &pass),
                _ => false,
            }
        }
        _ => {
            write
                .write_all(b"504 5.5.4 Unsupported authentication mechanism\r\n")
                .await?;
            return Ok(());
        }
    };

    if outcome {
        session.authenticated = true;
        write
            .write_all(b"235 2.7.0 Authentication succeeded\r\n")
            .await?;
    } else {
        write
            .write_all(b"535 5.7.8 Authentication credentials invalid\r\n")
            .await?;
    }
    Ok(())
}

/// AUTH PLAIN token is base64 of `[authzid] NUL authcid NUL passwd`.
fn verify_plain(credentials: &Credentials, token: &str) -> bool {
    let Some(decoded) = BASE64_STANDARD.decode(token.trim()).ok() else {
        return false;
    };
    let mut parts = decoded.split(|byte| *byte == 0);
    let _authzid = parts.next();
    let (Some(user), Some(pass)) = (parts.next(), parts.next()) else {
        return false;
    };
    match (std::str::from_utf8(user), std::str::from_utf8(pass)) {
        (Ok(user), Ok(pass)) => credentials.matches(user, pass),
        _ => false,
    }
}

fn decode(line: &str) -> Option<String> {
    let bytes = BASE64_STANDARD.decode(line.trim()).ok()?;
    String::from_utf8(bytes).ok()
}

/// Read one CRLF-terminated line, without the terminator. `None` on EOF. Lines
/// longer than `max` are truncated (the rest is drained) rather than buffered.
async fn read_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max: usize,
) -> std::io::Result<Option<String>> {
    let mut buffer = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        let read = tokio::io::AsyncReadExt::read(reader, &mut byte).await?;
        if read == 0 {
            return Ok(if buffer.is_empty() {
                None
            } else {
                Some(trim_crlf(buffer))
            });
        }
        if byte[0] == b'\n' {
            return Ok(Some(trim_crlf(buffer)));
        }
        if buffer.len() < max {
            buffer.push(byte[0]);
        }
    }
}

fn trim_crlf(mut buffer: Vec<u8>) -> String {
    if buffer.last() == Some(&b'\r') {
        buffer.pop();
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

/// Read the DATA block: raw bytes until a line containing only `.`, with SMTP
/// dot-unstuffing (a leading `.` on a line is removed). `None` if it exceeds the
/// size cap.
async fn read_data<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> std::io::Result<Option<Vec<u8>>> {
    let mut message = Vec::new();
    let mut line = Vec::new();
    let mut over = false;
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line).await?;
        if read == 0 {
            break; // client disconnected mid-DATA
        }
        // Strip the trailing CRLF/LF for the terminator check.
        let mut content = line.as_slice();
        if content.last() == Some(&b'\n') {
            content = &content[..content.len() - 1];
        }
        if content.last() == Some(&b'\r') {
            content = &content[..content.len() - 1];
        }
        if content == b"." {
            return Ok(if over { None } else { Some(message) });
        }
        // Dot-unstuffing: a line that began with "." had one added.
        let content = if content.first() == Some(&b'.') {
            &content[1..]
        } else {
            content
        };
        if content.len() > MAX_DATA_LINE || message.len() + content.len() + 2 > MAX_MESSAGE_BYTES {
            over = true; // keep draining until the terminator, then reject
            continue;
        }
        if !over {
            message.extend_from_slice(content);
            message.extend_from_slice(b"\r\n");
        }
    }
    Ok(None)
}

/// Split "VERB rest" into the first token and the remainder.
fn split_command(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    match line.find(|c: char| c.is_ascii_whitespace()) {
        Some(index) => (&line[..index], line[index..].trim_start()),
        None => (line, ""),
    }
}

/// Pull the address out of `FROM:<addr>` / `TO:<addr>` (optionally with
/// trailing ESMTP params). Falls back to the bare token after `:`.
fn angle_address(rest: &str) -> Option<String> {
    let after_colon = rest.split_once(':').map(|(_, tail)| tail).unwrap_or(rest);
    if let (Some(start), Some(end)) = (after_colon.find('<'), after_colon.find('>')) {
        if end > start {
            return Some(after_colon[start + 1..end].trim().to_owned());
        }
    }
    after_colon
        .split_ascii_whitespace()
        .next()
        .map(|token| token.to_owned())
}

fn one_line(message: &str) -> String {
    message.replace(['\r', '\n'], " ")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    use super::{MailSender, SendError, serve_connection};
    use crate::auth::Credentials;
    use crate::outgoing::OutgoingMail;

    #[derive(Clone, Default)]
    struct Recorder {
        sent: Arc<Mutex<Vec<OutgoingMail>>>,
        fail: bool,
    }

    impl MailSender for Recorder {
        async fn send(&self, mail: OutgoingMail) -> Result<(), SendError> {
            if self.fail {
                return Err(SendError::new("backend refused"));
            }
            self.sent.lock().unwrap().push(mail);
            Ok(())
        }
    }

    async fn read_reply(reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> String {
        // Read one line; for multiline replies, keep reading while the 4th char is '-'.
        loop {
            let mut line = Vec::new();
            tokio::io::AsyncBufReadExt::read_until(reader, b'\n', &mut line)
                .await
                .unwrap();
            let text = String::from_utf8_lossy(&line).into_owned();
            if text.as_bytes().get(3) == Some(&b'-') {
                continue;
            }
            return text;
        }
    }

    fn b64(text: &str) -> String {
        use base64::prelude::{BASE64_STANDARD, Engine as _};
        BASE64_STANDARD.encode(text)
    }

    async fn start(recorder: Recorder) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let creds = Credentials::new("gw-user", "gw-pass");
            let _ = serve_connection(stream, &creds, &recorder).await;
        });
        addr
    }

    #[tokio::test]
    async fn a_full_submission_reaches_the_sender() {
        let recorder = Recorder::default();
        let addr = start(recorder.clone()).await;
        let stream = TcpStream::connect(addr).await.unwrap();
        let (read_half, mut write) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        assert!(read_reply(&mut reader).await.starts_with("220"));
        write.write_all(b"EHLO me\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250"));

        write.write_all(b"AUTH LOGIN\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("334"));
        write
            .write_all(format!("{}\r\n", b64("gw-user")).as_bytes())
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("334"));
        write
            .write_all(format!("{}\r\n", b64("gw-pass")).as_bytes())
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("235"));

        write
            .write_all(b"MAIL FROM:<me@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250"));
        write
            .write_all(b"RCPT TO:<alice@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250"));
        write
            .write_all(b"RCPT TO:<hidden@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250"));
        write.write_all(b"DATA\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("354"));
        write
            .write_all(
                b"To: alice@example.com\r\nSubject: Hi\r\n\r\n.leading dot stays\r\n..dotted\r\n.\r\n",
            )
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("250"));
        write.write_all(b"QUIT\r\n").await.unwrap();

        let sent = recorder.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let mail = &sent[0];
        assert_eq!(mail.to, ["alice@example.com"]);
        assert_eq!(mail.bcc, ["hidden@example.com"]);
        assert_eq!(mail.subject, "Hi");
        // body: first line "leading dot stays" (one dot removed from "..leading"? no:
        // "\r\n.leading" -> after the blank line, line ".leading dot stays" unstuffs to
        // "leading dot stays"; "..dotted" -> ".dotted".
        let text = mail.text.as_deref().unwrap_or("");
        assert!(text.contains("leading dot stays"), "text was: {text:?}");
        assert!(text.contains(".dotted"), "text was: {text:?}");
    }

    #[tokio::test]
    async fn mail_before_auth_is_refused() {
        let addr = start(Recorder::default()).await;
        let stream = TcpStream::connect(addr).await.unwrap();
        let (read_half, mut write) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let _ = read_reply(&mut reader).await;
        write
            .write_all(b"MAIL FROM:<me@example.com>\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("530"));
    }

    #[tokio::test]
    async fn wrong_password_is_rejected() {
        let addr = start(Recorder::default()).await;
        let stream = TcpStream::connect(addr).await.unwrap();
        let (read_half, mut write) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let _ = read_reply(&mut reader).await;
        write.write_all(b"AUTH PLAIN\r\n").await.unwrap();
        assert!(read_reply(&mut reader).await.starts_with("334"));
        write
            .write_all(format!("{}\r\n", b64("\0gw-user\0nope")).as_bytes())
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("535"));
    }

    #[tokio::test]
    async fn a_backend_failure_is_reported_as_554() {
        let recorder = Recorder {
            fail: true,
            ..Default::default()
        };
        let addr = start(recorder).await;
        let stream = TcpStream::connect(addr).await.unwrap();
        let (read_half, mut write) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let _ = read_reply(&mut reader).await;
        write.write_all(b"AUTH PLAIN\r\n").await.unwrap();
        let _ = read_reply(&mut reader).await;
        write
            .write_all(format!("{}\r\n", b64("\0gw-user\0gw-pass")).as_bytes())
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("235"));
        write.write_all(b"MAIL FROM:<me@x.com>\r\n").await.unwrap();
        let _ = read_reply(&mut reader).await;
        write.write_all(b"RCPT TO:<a@x.com>\r\n").await.unwrap();
        let _ = read_reply(&mut reader).await;
        write.write_all(b"DATA\r\n").await.unwrap();
        let _ = read_reply(&mut reader).await;
        write
            .write_all(b"To: a@x.com\r\nSubject: s\r\n\r\nbody\r\n.\r\n")
            .await
            .unwrap();
        assert!(read_reply(&mut reader).await.starts_with("554"));
    }
}
