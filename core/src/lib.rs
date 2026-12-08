//! The mesh-chat engine: everything a frontend needs that is not a user interface.
//!
//! Every frontend (the terminal app in `cli_app/`, the desktop app in `web_app/`)
//! depends on this crate instead of talking to libp2p, rusqlite or the filesystem
//! itself. Nothing here knows about `ratatui`, `crossterm`, a terminal or a webview.
//!
//! - [`network`] owns the single libp2p `Swarm` and exposes commands/events.
//! - [`database`] owns the single SQLite connection: history, groups, unread
//!   markers, the outbox and file metadata.
//! - [`worker`] is the persistence layer on top of both: a request/reply `Store`
//!   plus the outbox poll loop with retry backoff.
//! - [`files`] stores received attachments and opens them with the OS viewer.
//! - [`identity`] loads or creates the ed25519 key that defines the `PeerId`.
//! - [`logging`] sends diagnostics to a log file, never to the UI's stdout.
//! - [`session`] is the frontend-facing facade: it wires the modules above into one
//!   object and translates engine events into a serializable [`session::view`]
//!   snapshot that any UI can render.

pub mod database;
pub mod files;
pub mod identity;
pub mod logging;
pub mod network;
pub mod session;
pub mod worker;
