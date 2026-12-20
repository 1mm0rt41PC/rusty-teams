//! Live end-to-end check of the Outlook REST `send_mail` path.
//!
//! Self-send only (GUARDRAILS): it reads the signed-in account's own address
//! from `/me` and sends one plain-text mail there, so nothing reaches anyone
//! else. A `202` means the in-page `outlook.office.com/Mail.Send` token works.
//!
//! Needs a browser on the CDP endpoint, signed in to Teams web:
//!   CDP_ENDPOINT=http://127.0.0.1:9222 cargo run -p graph --example mail_send_probe

use graph::Graph;
use session::{DEFAULT_ENDPOINT, Session};

#[tokio::main]
async fn main() {
    let endpoint = std::env::var("CDP_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.to_owned());
    let graph = Graph::new(Session::connect(&endpoint).await.expect("browser"));

    let me = graph.me().await.expect("read /me");
    let address = me
        .mail
        .clone()
        .expect("the signed-in account has a mailbox address");
    println!("self-send target: {address}");

    match graph
        .send_mail(
            std::slice::from_ref(&address),
            "rusty-teams send_mail probe",
            "Self-send test through the Outlook REST sendmail path. \
             If this landed, outlook.office.com/Mail.Send works from the Teams tab.",
        )
        .await
    {
        Ok(()) => println!("accepted (202): check the inbox and Sent Items of {address}"),
        Err(error) => println!("send failed: {error}"),
    }
}
