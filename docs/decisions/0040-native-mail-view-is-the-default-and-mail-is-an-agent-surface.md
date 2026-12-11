---
status: proposed
date: 2026-12-11
supersedes: 0039
---

# ADR 0040: The native mail view is the default, and mail is an agent (MCP) surface

## Context

ADR 0039 made the embedded Outlook web view the default and kept the native inbox as an
off-by-default debug view, on the argument (PR #266 review) that a native mail client is a
second app to maintain while Outlook on the web already does everything.

Two things move the balance back:

- **Linux and macOS have no embedded web view.** The web view is `#[cfg(windows)]` only
  (WebView2, `crates/webview`). On those platforms "open in the app" cannot work, so the
  default web-view path leaves non-Windows users with only "open the browser" — the app
  shows no mail of its own. A native view is the only in-app mail they can have.
- **Mail is now an agent surface.** The MCP server exposes the mailbox to agents through the
  Outlook REST API (list/search/read/move/draft/send, see `crates/graph/src/mail.rs` and the
  `mcp` crate). Once the data already flows natively for the agent, rendering it natively for
  the person is a small step, and it keeps one code path that every platform shares.

## Decision

The **native inbox view is the default** mail UI, on every platform (`mail_native_view` on by
default). The Mail button in the rail stays on by default and opens the native list and
preview (Graph `GET /me/mailFolders/inbox/messages`, newest 50; `GET /me/messages/{id}` for
the body; marked read on open).

The **embedded Outlook web view is opt-in and Windows-only** (`mail_open_in_app` off by
default). A Windows user who prefers the full Outlook client turns on "Open Mail in the app"
(Settings > General); elsewhere the setting is not shown and the native view is used. "Open in
Outlook" from a message still opens the web view (Windows) or the browser (otherwise).

Mail is also an **agent surface**: with the MCP "Mail" permission on, agents read, search,
file, draft and send through the Outlook REST API. Sending and other writes are gated per tool
by the MCP review/approval setting (see the MCP settings).

## Consequences

- Every platform has an in-app mail view, not just Windows. Linux and macOS no longer fall
  back to the browser by default.
- The native view carries more weight than a debug view did: it is the thing most users see.
  Its limits from ADR 0039 still hold (bodies over 256 KiB are cut with a pointer to Outlook;
  remote images are not fetched; parse errors never carry mail content into the diagnostics
  log).
- The web view is still there for Windows users who want the full Outlook client, one setting
  away; it is simply no longer the default.
- Two mail code paths exist on purpose: Graph for the native inbox view, Outlook REST for the
  agent tools (the Teams client is pre-consented to `Mail.Send`/`Mail.ReadWrite` on the
  `outlook.office.com` resource, but not to `Mail.Send` on Graph).
- If a tenant does not grant mail access to the Teams client, the native view shows no
  messages and the failure is written once to the diagnostics log, as before.
