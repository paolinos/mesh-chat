//! The mesh-chat engine: libp2p networking and SQLite persistence.
//!
//! Every frontend (the terminal app in `cli_app/`, the future desktop app)
//! depends on this crate instead of talking to libp2p or rusqlite directly.
//!
//! - [`network`] owns the single libp2p `Swarm` and exposes commands/events.
//! - [`database`] owns the single SQLite connection: history, groups, unread
//!   markers, the outbox and file metadata.
//!
//! The crate deliberately has no rendering dependency (`ratatui`, `crossterm`).

pub mod database;
pub mod network;
