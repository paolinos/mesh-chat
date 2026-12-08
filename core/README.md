# mesh-core

The engine of mesh-chat: **libp2p networking** and **SQLite persistence**, with no
rendering dependency.

## Description

`core/` is a Cargo library package (`name = "mesh-core"`, so `use mesh_core::…`) that
holds everything a mesh-chat frontend needs to talk to peers and to remember what it
said. It was extracted verbatim from the original single-crate app, so its behaviour is
unchanged — only its location is new.

- **Two public modules:** [`network`](src/network) (the libp2p swarm) and
  [`database`](src/database) (chat history, groups, unread markers, outbox).
- **Rendering-free by design.** 8 dependencies total: `libp2p` 0.57 (`mdns`, `tokio`,
  `tcp`, `dns`, `noise`, `yamux`, `identify`, `request-response`, `cbor`, `gossipsub`),
  `tokio`, `futures`, `serde`, `serde_json`, `tracing`, `rusqlite` (bundled) and
  `tempfile` for tests. There is no `ratatui`, `crossterm` or terminal type anywhere in
  here, which is what lets the terminal app and a future desktop app share one engine.
- **Never depends on `cli_app/`.** Anything a frontend needs is `pub`.
- **Size:** ~2.3k lines across 6 Rust files and 3 SQL migrations. **28 unit tests**
  live next to the code they cover (`make core:test`): 10 `database`, 7 `protocol`,
  6 `network`, 3 `events`, 2 `behaviour`.

## High level architecture

The crate is two independent async owners that communicate with the rest of the program
only through channels and plain structs. Nothing in here spawns a UI, opens a file
dialog or knows what a screen is.

```
            frontend (cli_app worker + UI, or a future desktop app)
                  │ NetworkCommand                  ▲ NetworkEvent
                  ▼                                 │
      ┌───────────────────────┐   shared wire    ┌──┴────────────────────┐
      │ core::network         │ ◀── types ─────▶ │ core::database        │
      │ owns the one Swarm    │  (protocol.rs)   │ owns the one          │
      └───────────┬───────────┘                  │ rusqlite::Connection  │
                  │                              └──────────┬────────────┘
        mDNS · Noise/TCP · request-response                 │ migrations 0001–0003
        gossipsub presence                                  ▼
                  ▼                                     chat.db
              LAN peers
```

### `network` — owns the only Swarm

- [`mod.rs`](src/network/mod.rs) — `spawn()` builds the swarm (TCP + Noise + Yamux +
  DNS) and returns a `NetworkHandle { peer_id, task }`; the single `run_loop` task is the
  only thing that ever polls it. Inbound: `mpsc::Receiver<NetworkCommand>`. Outbound:
  `mpsc::Sender<NetworkEvent>`.
  - `NetworkCommand::{SendChat, SendDirect, Shutdown}` — broadcast to all peers, or one
    request to an explicit recipient list (chat, invite, member update).
  - `NetworkEvent::{PeerDiscovered, PeerExpired, PeerConnected, PeerDisconnected,
    Presence, MessageReceived, MessageAck, GroupInviteReceived, MemberAddedReceived,
    DeliveryReport, Error}`.
  - **ACK correlation:** every outbound request is remembered as
    `PendingRequest::Outbox { outbox_id }` (phase 3) or the legacy
    `Legacy { message_id, peer }` fallback, so a response turns back into the right
    `DeliveryReport`.
- [`protocol.rs`](src/network/protocol.rs) — the wire format: `ChatRequest`,
  `ChatResponse`, `ChatMessage`, `Attachment`, `Presence`, plus the versioned protocol id
  `/p2p-chat/1.0.0` and the `chat/presence` gossip topic. New fields are added with
  `#[serde(default)]` so payloads from older peers still deserialize.
- [`behaviour.rs`](src/network/behaviour.rs) — composes mDNS + identify +
  request-response + gossipsub into one `ChatBehaviour`.
- [`events.rs`](src/network/events.rs) — pure, testable helpers: address dedup,
  `should_initiate_dial` (deterministic so exactly one side dials), `display_name` /
  `short_peer_id`.

### `database` — owns the only SQLite connection

[`database/mod.rs`](src/database/mod.rs) wraps a single `rusqlite::Connection`. A caller
must keep exactly one `Database` and drive it from one task (in mesh-chat that task is
the worker in `cli_app`).

- `open()` runs three migrations inline via `include_str!`: `0001_schema.sql`
  (`peers`, `messages`, `groups`, `group_members`, `outbox` + indexes),
  `0002_unread.sql` (`unread_conversations`), `0003_attachments.sql`
  (`message_attachments`).
- Writes: `upsert_local_peer`, `set_peer_online`, `insert_incoming_message`,
  `save_outgoing`, `create_group`, `queue_group_invite`, `apply_group_invite`,
  `apply_member_added`, `clear_unread`.
- Outbox lifecycle: `claim_due(now, limit)` → `ack(outbox_id)` /
  `fail(outbox_id, error)` with exponential, capped backoff; `reset_in_flight_for_peer`
  and `reset_runtime_state` clear stale presence and in-flight rows at startup.
- Reads: `history()` returns one `History { peers, messages, groups,
  pending_message_ids, unread }` snapshot; `insert_incoming_message` dedupes by message
  id, so a redelivered ACK never creates a duplicate row.
- Errors: one `DatabaseError` (from `rusqlite`, `serde_json` or `io`) and
  `database::Result<T>`.

### Invariants

1. One `Swarm`, one task polling it (`network::spawn`).
2. One `rusqlite::Connection`, one owner (`Database`).
3. Outbox stores one row per **(message, recipient)** so group fan-out is acknowledged
   individually, and rows are only claimed for peers that are online.
4. No UI, no terminal, no filesystem writes beyond the `chat.db` path it is given.

## Folder structure

```
core/
├── Cargo.toml                          # package mesh-core; deps via workspace inheritance
└── src/
    ├── lib.rs                          # crate docs + `pub mod database; pub mod network;`
    ├── network/
    │   ├── mod.rs                      # swarm task, NetworkCommand/NetworkEvent, ACK correlation
    │   ├── protocol.rs                 # wire types, protocol id, presence topic
    │   ├── behaviour.rs                # mDNS + identify + request-response + gossipsub
    │   └── events.rs                   # pure discovery/dial/naming helpers
    └── database/
        ├── mod.rs                      # Database API, migrations, history, outbox
        └── migration/
            ├── 0001_schema.sql         # peers, messages, groups, group_members, outbox
            ├── 0002_unread.sql         # unread_conversations
            └── 0003_attachments.sql    # message_attachments
```

Every module carries its own `#[cfg(test)] mod tests`, so tests move with the code.
Use `make core:build` and `make core:test`; `make test` at the repo root runs this crate
and the app together. See the [root README](../README.md) for the product and
[cli_app/README.md](../cli_app/README.md) for the frontend that consumes this library.
