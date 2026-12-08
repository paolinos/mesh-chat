# mesh-core

The engine of mesh-chat: libp2p networking, SQLite persistence, the outbox worker and a
frontend-facing session facade — with no rendering dependency.

## Description

`core/` is a Cargo library package (`name = "mesh-core"`, so `use mesh_core::…`) holding
everything both frontends share: [`cli_app`](../cli_app/README.md) (terminal) and
[`web_app`](../web_app/README.md) (desktop). It started as a verbatim extraction of the
original single-crate app's `network` and `database`, and has since absorbed the worker,
the file helpers, identity, logging and the new session layer.

- **Seven public modules:**
  [`network`](src/network), [`database`](src/database), [`worker`](src/worker.rs),
  [`files`](src/files.rs), [`identity`](src/identity.rs), [`logging`](src/logging.rs)
  and [`session`](src/session).
- **Rendering-free by design.** 11 runtime dependencies — `libp2p` 0.57 (`mdns`, `tokio`,
  `tcp`, `dns`, `noise`, `yamux`, `identify`, `request-response`, `cbor`, `gossipsub`),
  `tokio`, `futures`, `serde`, `serde_json`, `uuid`, `indexmap`, `tracing`,
  `tracing-subscriber`, `rusqlite` (bundled), `time` — plus `tempfile` for tests. No
  `ratatui`, no `crossterm`, no terminal or webview type appears here.
- **Never depends on a frontend.** Anything a UI needs is `pub`.
- **Size:** ~5.6k lines across 13 files (including 583 lines of session tests) and 3 SQL
  migrations. **63 unit tests** (`make core:test`): 16 `session`, 10 `database`,
  7 `protocol`, 7 `worker`, 6 `network`, 4 `view`, 3 `identity`, 3 `files`, 3 `events`,
  2 `logging`, 2 `behaviour`.

## High level architecture

Two independent async owners do the real work; `session` is the single door a frontend
walks through. Nothing in this crate knows what a screen is.

```
        frontend (cli_app TUI, web_app React)
              │ Action                        ▲ UiEvent / Snapshot
              ▼                               │
      ┌───────────────────────────────────────────────┐
      │ core::session   State + Effect, serde view     │
      └───────┬───────────────────────────────┬───────┘
              │                               │
      ┌───────▼────────┐  shared wire   ┌─────▼──────────┐
      │ core::network  │ ◀── types ───▶ │ core::worker   │──▶ core::database ──▶ chat.db
      │ owns the Swarm │  (protocol.rs) │ owns the one   │      (one SQLite conn)
      └───────┬────────┘                │ SQLite conn    │
              │                         └───────┬────────┘
   mDNS · Noise/TCP · request-response          │ files.rs
   gossipsub presence                           ▼
              ▼                            downloads/
          LAN peers
```

### `session` — the frontend contract

[`session/mod.rs`](src/session/mod.rs) is the only module a new frontend should need.

- `Session::start(data_dir, username)` boots identity → swarm → worker, restores
  `History`, and returns a handle. One task owns the state; commands come in on an
  unbounded channel, deltas go out on a `broadcast`.
- `dispatch(Action)` sends work; `snapshot()` pulls the full frame; `subscribe()` gets the
  `UiEvent` stream; `shutdown()` stops the swarm and the worker with a 2 s timeout each.
- **`State` is pure.** Its handlers return `Vec<Effect>` (`SaveOutgoing`, `RecordIncoming`,
  `MarkRead`, `CreateGroup`, `QueueInvite`) and the thin task loop applies them to the
  `Store`. That is why the whole domain is unit-tested with no swarm and no database.
- [`session/view.rs`](src/session/view.rs) is the serializable contract: `Snapshot`,
  `UiEvent`, `Action`, `PeerView`, `MessageView`, `ConversationView`, `GroupView`. Enums
  are internally tagged (`type`/`kind`) so TypeScript gets a discriminated union; struct
  fields stay snake_case. **`web_app/src/bridge/types.ts` mirrors this file.**
- `peer_hue()` reproduces the TUI's FNV-1a colour hash, so a peer keeps the same colour in
  both apps.

### `network` — owns the only Swarm

- [`mod.rs`](src/network/mod.rs) — `spawn()` builds the swarm (TCP + Noise + Yamux + DNS)
  and returns `NetworkHandle { peer_id, task }`; the single `run_loop` task is the only
  thing that polls it. Inbound: `mpsc::Receiver<NetworkCommand>`, outbound:
  `mpsc::Sender<NetworkEvent>`.
  - `NetworkCommand::{SendChat, SendDirect, Shutdown}`.
  - `NetworkEvent::{PeerDiscovered, PeerExpired, PeerConnected, PeerDisconnected,
    Presence, MessageReceived, MessageAck, GroupInviteReceived, MemberAddedReceived,
    DeliveryReport, Error}`.
  - **ACK correlation:** each outbound request is remembered as
    `PendingRequest::Outbox { outbox_id }` or the legacy `Legacy { message_id, peer }`, so
    a response becomes the right `DeliveryReport`.
- [`protocol.rs`](src/network/protocol.rs) — wire types `ChatRequest`, `ChatResponse`,
  `ChatMessage`, `Attachment`, `Presence`, the protocol id `/p2p-chat/1.0.0` and the
  `chat/presence` topic. New fields use `#[serde(default)]` so older peers still parse.
- [`behaviour.rs`](src/network/behaviour.rs) — mDNS + identify + request-response +
  gossipsub composed into `ChatBehaviour`.
- [`events.rs`](src/network/events.rs) — pure helpers: address dedup,
  `should_initiate_dial` (deterministic, so exactly one side dials), `display_name`.

### `worker` — owns the only SQLite connection

[`worker.rs`](src/worker.rs) runs `Database` on a blocking task behind a request/reply
API. A caller keeps one `Store`.

- `spawn(db_path, data_dir, me, username, network_tx)` opens the database, resets stale
  presence/in-flight rows, registers the local peer and starts `worker_loop`.
- Commands: `LoadHistory`, `SaveOutgoing`, `CreateGroup`, `QueueGroupInvite`,
  `IncomingMessage`, `MarkConversationRead`, `PeerOnline`, `PeerOffline`,
  `GroupInviteApplied`, `MemberAddedApplied`, `DeliveryReport`, `Shutdown`.
- `poll_due` claims up to `CLAIM_BATCH = 32` due outbox rows every `POLL_INTERVAL = 500 ms`,
  sends them, and records `ack`/`fail` (capped exponential backoff, only for online peers).
- Events out: `WorkerEvent::{PendingChanged, DeliveryFailed, AttachmentsStored}`.
- `observe_network_event` is fire-and-forget, which is what lets presence flush the outbox.

### `database`, `files`, `identity`, `logging`

- [`database/mod.rs`](src/database/mod.rs) — one `rusqlite::Connection` with
  `PRAGMA journal_mode = WAL; busy_timeout = 5000`, three `include_str!` migrations
  (`0001_schema.sql`: `peers`, `messages`, `groups`, `group_members`, `outbox`;
  `0002_unread.sql`: `unread_conversations`; `0003_attachments.sql`:
  `message_attachments`), and the outbox lifecycle `claim_due → ack / fail`.
  `history()` returns one `History { peers, messages, groups, pending_message_ids, unread }`.
- [`files.rs`](src/files.rs) — `store_incoming_file` (`<YYYYMMDD>_<username>_<filename>`,
  `unique_path` dedup), `open_with_os`, `MAX_ATTACHMENT_BYTES = 15 MB`.
- [`identity.rs`](src/identity.rs) — `load_or_create_identity` writes the ed25519 key
  `0600` in one step; the file is authoritative for the `PeerId`.
- [`logging.rs`](src/logging.rs) — `init_logging` appends `tracing` output to `chat.log`
  (honouring `RUST_LOG`) and creates the parent directory, so stdout stays free for the UI.

### Invariants

1. One `Swarm`, one task polling it.
2. One `rusqlite::Connection`, owned by the worker task.
3. One outbox row per **(message, recipient)**, claimed only for peers that are online.
4. `State` performs no I/O: it returns `Effect`s and the task loop applies them.
5. No UI, no terminal, no webview — the only filesystem writes are the key, log, db and
   downloads under the `data_dir` it is handed.

## Folder structure

```
core/
├── Cargo.toml                      # package mesh-core; deps via workspace inheritance
└── src/
    ├── lib.rs                      # module list + crate docs
    ├── session/
    │   ├── mod.rs                  # Session actor, State, Effect, run_loop   (1261)
    │   ├── view.rs                 # serde UI contract: Snapshot/UiEvent/Action (273)
    │   └── tests.rs                # 16 state-machine tests, no I/O             (583)
    ├── network/
    │   ├── mod.rs                  # swarm task, commands/events, ACK correlation (642)
    │   ├── protocol.rs             # wire types, protocol id, presence topic      (222)
    │   ├── behaviour.rs            # mDNS + identify + request-response + gossipsub (83)
    │   └── events.rs               # pure discovery/dial/naming helpers            (83)
    ├── database/
    │   ├── mod.rs                  # Database API, migrations, history, outbox   (1147)
    │   └── migration/*.sql         # schema, unread, attachments
    ├── worker.rs                   # Store, worker_loop, poll_due, backoff        (958)
    ├── files.rs                    # downloads dir, sanitize, open_with_os        (139)
    ├── identity.rs                 # identity.key load/create, 0600               (90)
    └── logging.rs                  # chat.log via tracing                         (72)
```

Every module carries its own `#[cfg(test)] mod tests`; `session` keeps its tests in a
sibling file because they are long. Use `make core:build` and `make core:test`. See the
[root README](../README.md) for the product, and the two frontend READMEs for what is
built on top.
