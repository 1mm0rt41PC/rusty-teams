//! Read-only diagnostic for the "harvest the OWA token in-page" idea.
//!
//! The in-page acquire path (`assets/fetch.js`) reads the MSAL cache of the
//! open app tab and mints an access token for the asked resource/scope by
//! replaying a refresh token it finds there. The token never leaves the page;
//! here we only report whether one could be minted, its byte length, and the
//! refresh error when it cannot, so we learn which mail scopes are reachable
//! from the tokens already present.
//!
//! What this probe deliberately does NOT do: print any token, send any mail,
//! or write anything. It answers one question — can this client mint a
//! mail-capable token from the refresh tokens in the page, and under which
//! resource/scope?
//!
//! Caveat on origin: this client attaches to `App::Teams` (and `App::Personal`)
//! only; `outlook.*` are retired hosts (`browser/src/targets.rs`). So this runs
//! against the *Teams* tab's MSAL cache. The Teams first-party client is not
//! granted `Mail.Send` (see `graph/src/mailbox.rs`), so expect "not granted"
//! here for Graph mail scopes. A refresh token with mail scope lives in an
//! Outlook (OWA) origin; reaching it needs an Outlook `App` origin wired into
//! `app.rs`/`origins()`. This probe is the measurement that tells us whether
//! that extra work is the only missing piece.
//!
//! Run against a live browser session:
//!   CDP_ENDPOINT=http://127.0.0.1:9222 cargo run -p session --example outlook_token_probe

use serde_json::json;
use session::{App, DEFAULT_ENDPOINT, GRAPH, Scope, Session};

/// Outlook / substrate resources that carry mail scopes for OWA and the native clients.
const OUTLOOK: &str = "https://outlook.office.com";
const SUBSTRATE: &str = "https://substrate.office.com";

#[tokio::main]
async fn main() {
    let endpoint = std::env::var("CDP_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.to_owned());
    let session = Session::connect(&endpoint).await.expect("browser");

    // The mail scopes worth trying, by resource. `.default` asks for whatever
    // the refresh token's client is already consented to against that resource.
    let candidates = [
        ("graph Mail.Send", Scope::new(GRAPH, "Mail.Send")),
        ("graph Mail.ReadWrite", Scope::new(GRAPH, "Mail.ReadWrite")),
        ("outlook Mail.Send", Scope::new(OUTLOOK, "Mail.Send")),
        (
            "outlook Mail.ReadWrite",
            Scope::new(OUTLOOK, "Mail.ReadWrite"),
        ),
        ("outlook .default", Scope::new(OUTLOOK, ".default")),
        ("substrate .default", Scope::new(SUBSTRATE, ".default")),
    ];

    println!("== mail token acquisition from the {} tab ==", App::Teams);
    for (label, scope) in candidates {
        // `return token.length` reports reach without ever surfacing the token.
        match session
            .run_with_token(
                App::Teams,
                &scope,
                "return {len: token.length};",
                &json!({}),
                false,
            )
            .await
        {
            Ok(value) => {
                let len = value.get("len").and_then(serde_json::Value::as_u64);
                println!("  {label:<24} MINTED (token {} chars)", len.unwrap_or(0));
            }
            Err(error) => println!("  {label:<24} none: {error}"),
        }
    }

    // Which client apps have tokens sitting in this page's cache? Plain (unsealed)
    // entries only, and never the secret: clientId + credentialType + target.
    println!("\n== plain MSAL cache entries in the {} tab ==", App::Teams);
    let inventory = r#"
        const seen = [];
        let sealed = 0;
        for (let i = 0; i < localStorage.length; i++) {
          const key = localStorage.key(i);
          let entry;
          try { entry = JSON.parse(localStorage.getItem(key)); } catch (e) { continue; }
          if (!entry || typeof entry !== 'object') continue;
          if (entry.id && entry.nonce && entry.data) { sealed++; continue; }
          if (entry.credentialType === 'AccessToken' || entry.credentialType === 'RefreshToken') {
            seen.push({
              clientId: entry.clientId || null,
              type: entry.credentialType,
              target: entry.target || null,
            });
          }
        }
        return {sealed, entries: seen};
    "#;
    match session
        .run_page_script(App::Teams, inventory, &json!({}))
        .await
    {
        Ok(value) => {
            let sealed = value
                .get("sealed")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            println!("  sealed entries (not shown, acquire unseals them at mint time): {sealed}");
            match value.get("entries").and_then(serde_json::Value::as_array) {
                Some(entries) if !entries.is_empty() => {
                    for entry in entries {
                        let client = entry
                            .get("clientId")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("?");
                        let kind = entry
                            .get("type")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("?");
                        let target = entry
                            .get("target")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        println!("  {kind:<12} {client}  [{target}]");
                    }
                }
                _ => println!("  (no plain access/refresh tokens; they are all sealed)"),
            }
        }
        Err(error) => println!("  cache read failed: {error}"),
    }
}
