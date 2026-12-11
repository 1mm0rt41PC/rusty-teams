//! Mini POC of the mail filing flow, end to end, on the signed-in mailbox:
//!   1. create a draft (an unsent message) addressed to yourself,
//!   2. create the folder "POC_Rusty" (reuse it if it already exists),
//!   3. move the draft into POC_Rusty,
//!   4. list every mail folder in the console.
//!
//! It touches only your own mailbox and leaves a draft filed in a folder named
//! after this POC, easy to find and delete. Self-addressed, nothing is sent.
//!
//!   CDP_ENDPOINT=http://127.0.0.1:9222 cargo run -p graph --example mail_poc_probe

use graph::Graph;
use serde_json::Value;
use session::{DEFAULT_ENDPOINT, Session};

const FOLDER: &str = "POC_Rusty";

/// The id of an existing top-level folder whose name is `name`, if any.
fn find_folder<'a>(folders: &'a Value, name: &str) -> Option<&'a str> {
    folders
        .get("folders")?
        .as_array()?
        .iter()
        .find(|folder| folder.get("name").and_then(Value::as_str) == Some(name))?
        .get("id")?
        .as_str()
}

#[tokio::main]
async fn main() {
    let endpoint = std::env::var("CDP_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.to_owned());
    let graph = Graph::new(Session::connect(&endpoint).await.expect("browser"));

    let me = graph.me().await.expect("read /me");
    let address = me.mail.clone().expect("the account has a mailbox address");

    // 1. Draft.
    println!("== 1. create draft ==");
    let draft = graph
        .create_draft(
            std::slice::from_ref(&address),
            "rusty-teams POC draft",
            "Draft created by mail_poc_probe, filed into POC_Rusty. Safe to delete.",
        )
        .await
        .expect("create draft");
    let draft_id = draft["id"].as_str().expect("draft id").to_owned();
    println!("  draft id: {draft_id}");

    // 2. Folder (create, or reuse the existing one).
    println!("\n== 2. ensure folder {FOLDER:?} ==");
    let folder_id = match graph.create_mail_folder(FOLDER).await {
        Ok(folder) => {
            let id = folder["id"].as_str().expect("folder id").to_owned();
            println!("  created, id: {id}");
            id
        }
        Err(error) => {
            println!("  create failed ({error}); looking for an existing one");
            let folders = graph.mail_folders().await.expect("list folders");
            find_folder(&folders, FOLDER)
                .expect("POC_Rusty folder not found after a failed create")
                .to_owned()
        }
    };

    // 3. Move the draft into it.
    println!("\n== 3. move draft into {FOLDER:?} ==");
    let moved = graph
        .move_mail(&draft_id, &folder_id)
        .await
        .expect("move draft");
    println!("  moved, new id: {}", moved["id"].as_str().unwrap_or("?"));

    // 4. List every folder.
    println!("\n== 4. all mail folders ==");
    let folders = graph.mail_folders().await.expect("list folders");
    for folder in folders["folders"].as_array().into_iter().flatten() {
        let marker = if folder["id"].as_str() == Some(folder_id.as_str()) {
            " <- POC_Rusty"
        } else {
            ""
        };
        println!(
            "  {:<24} total={:<4} unread={:<4}{marker}",
            folder["name"].as_str().unwrap_or("?"),
            folder["total"],
            folder["unread"],
        );
    }
}
