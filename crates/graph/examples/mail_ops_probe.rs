//! Live, read-only check of the mail operations behind the agent tools:
//! `mail_folders`, `list_mail` (inbox) and `search_mail`. It only reads, so it
//! changes nothing in the mailbox (no move, no send — those have their own
//! paths; send is checked by `mail_send_probe`).
//!
//! Needs a browser on the CDP endpoint, signed in to Teams web:
//!   CDP_ENDPOINT=http://127.0.0.1:9222 cargo run -p graph --example mail_ops_probe
//! Optional: MAIL_QUERY="budget" to change the search term.

use graph::Graph;
use serde_json::Value;
use session::{DEFAULT_ENDPOINT, Session};

fn rows(value: &Value, key: &str) -> Vec<Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

#[tokio::main]
async fn main() {
    let endpoint = std::env::var("CDP_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.to_owned());
    let graph = Graph::new(Session::connect(&endpoint).await.expect("browser"));

    println!("== mail_folders ==");
    match graph.mail_folders().await {
        Ok(value) => {
            let folders = rows(&value, "folders");
            println!("{} folder(s)", folders.len());
            for folder in folders.iter().take(20) {
                println!(
                    "  {:<22} total={:<4} unread={:<4} id={}",
                    folder["name"].as_str().unwrap_or("?"),
                    folder["total"],
                    folder["unread"],
                    folder["id"].as_str().unwrap_or("?"),
                );
            }
        }
        Err(error) => println!("failed: {error}"),
    }

    println!("\n== mail_folder_tree (full paths) ==");
    match graph.mail_folder_tree().await {
        Ok(value) => {
            for folder in rows(&value, "folders") {
                println!(
                    "  {:<40} total={:<4} unread={}",
                    folder["path"].as_str().unwrap_or("?"),
                    folder["total"],
                    folder["unread"],
                );
            }
        }
        Err(error) => println!("failed: {error}"),
    }

    println!("\n== list_mail inbox (newest 10) ==");
    match graph.list_mail("inbox", 10).await {
        Ok(value) => {
            for message in rows(&value, "messages") {
                let flag = if message["is_read"].as_bool() == Some(true) {
                    " "
                } else {
                    "*"
                };
                println!(
                    "  {flag} {}  —  {}  ({})",
                    message["subject"].as_str().unwrap_or("(no subject)"),
                    message["from"].as_str().unwrap_or("?"),
                    message["received"].as_str().unwrap_or("?"),
                );
            }
        }
        Err(error) => println!("failed: {error}"),
    }

    let query = std::env::var("MAIL_QUERY").unwrap_or_else(|_| "report".to_owned());
    println!("\n== search_mail {query:?} (top 5) ==");
    match graph.search_mail(&query, 5).await {
        Ok(value) => {
            let hits = rows(&value, "messages");
            println!("{} hit(s)", hits.len());
            for message in hits {
                println!(
                    "  {}  —  {}",
                    message["subject"].as_str().unwrap_or("(no subject)"),
                    message["from"].as_str().unwrap_or("?"),
                );
            }
        }
        Err(error) => println!("failed: {error}"),
    }
}
