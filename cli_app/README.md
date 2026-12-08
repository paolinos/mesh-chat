# cli_app — mesh-chat terminal frontend

The terminal app: a ratatui TUI plus a `--simple` line-by-line mode, built on top of
[`mesh-core`](../core/README.md).

## Description

`cli_app/` is the binary package (`name = "mesh-chat"`, so `make cli:build` produces
`target/release/mesh-chat`). It is one **frontend** of the mesh-chat engine: everything
that speaks libp2p or SQLite lives in [`core/`](../core/README.md), and this crate holds
argument parsing, identity/logging helpers, the database worker and all UI code.

- **Two UIs, chosen by flag:** full-screen TUI by default, `--simple` for a plain
  line-by-line prompt. There is no automatic fallback: the TUI always needs a real
  terminal, since it uses the alternate screen and raw mode.
- **Workspace member, not a standalone crate:** deps are inherited from
  `[workspace.dependencies]`; the version here (`0.1.0`) is the source of the
  `v<version>` release tag read by `scripts/release.sh`.
- **Size:** ~5.3k lines across 11 files. **66 unit tests** (`make cli:test`), including
  two end-to-end scenario suites for autocomplete and unread markers.
- **Runtime files** live in `--data-dir DIR` (default `data`, relative to the process
  working directory): `identity.key` (ed25519 keypair, created `0600`), `chat.db`,
  `chat.log`, and `downloads/` for received attachments.

## High level architecture

Three independent async owners, wired together in `main.rs` and connected only by
channels. Each owns exactly one resource, and the UI never touches SQL or the swarm
directly.

```
┌────────────────────┐  NetworkCommand   ┌─────────────────────┐
│  ui/               │──────────────────▶│  worker.rs Store    │
│  TUI or --simple   │◀──────────────────│  worker_loop +      │
└─────────┬──────────┘  WorkerEvent      │  poll_due (outbox)  │
          │                              └──────────┬──────────┘
          │ NetworkEvent                    Database│ API
          │                              ┌──────────▼──────────┐
          │                              │  core::database     │──▶ chat.db
          │                              │  (one SQLite conn)  │
          │                              └─────────────────────┘
          │        NetworkCommand                    ┌─────────────────┐
          └────────────────────────────────────────▶ │  core::network  │◀──▶ LAN peers
                               NetworkEvent ◀─────── │  (one Swarm)    │
                                                     └─────────────────┘
```

### Startup wiring (`src/main.rs`)

1. Parse `--data-dir DIR`, `--simple`, `-h|--help`; create the data directory.
2. `init_logging(data/chat.log)` — `tracing` writes to the log file, never stdout, so
   the TUI keeps the screen.
3. `ui::cli::prompt_username()` (pre-TTY, so it cannot corrupt the alternate screen).
4. `load_or_create_identity(data/identity.key)` — the key file is authoritative for the
   `PeerId`; `write_new_private` creates it `0600` in one step (no write-then-chmod
   window).
5. `mesh_core::network::spawn(...)` on a 64-slot command channel and a 128-slot event
   channel → `NetworkHandle { peer_id, task }`.
6. `worker::Store::spawn(chat.db, data_dir, peer_id, username, command_tx)` → the worker
   task is the **only** holder of the SQLite connection.
7. A **relay task** mirrors every `NetworkEvent` into `store.observe_network_event()`
   *before* forwarding it to the UI, so a presence event flushes the outbox while the
   same event repaints the screen.
8. `ui::run` (TUI) or `ui::cli::run` (`--simple`); on exit, `NetworkCommand::Shutdown`
   and `store.shutdown()` are issued and the tasks are awaited.

### `worker.rs` — the persistence layer (958 lines)

A request/reply API over the core `Database`: `WorkerCommand::{LoadHistory,
SaveOutgoing, CreateGroup, QueueGroupInvite, IncomingMessage, MarkConversationRead,
PeerOnline, PeerOffline, GroupInviteApplied, MemberAddedApplied, DeliveryReport,
Shutdown}`, each with a one-shot `Reply<T>` where the caller needs an answer. It emits
`WorkerEvent::{PendingChanged, DeliveryFailed, AttachmentsStored}` so the UI can move a
message from "pending" to "delivered". A `worker_loop` handles commands while `poll_due`
claims up to `CLAIM_BATCH = 32` due outbox rows every `POLL_INTERVAL = 500 ms`, sends
them, and records `ack`/`fail` (which applies the capped exponential backoff in core).

### `files.rs` — attachments on disk (139 lines)

`downloads_dir` / `ensure_downloads_dir`, `store_incoming_file` (flat, dated naming
`<YYYYMMDD>_<username>_<filename>`, collisions resolved by `unique_path` as
`name (1).ext`), `open_with_os` (`open` on macOS, `xdg-open` on Linux, `cmd /C start` on
Windows) and `MAX_ATTACHMENT_BYTES = 15 MB`. File sharing is **DM-only**; `ui/input.rs`
rejects `/file` in `#general` and in groups.

### `ui/` — everything the user sees

| File | Role |
|---|---|
| `app.rs` (1224) | `App` state, `Peer`, `Group`, `ChatLine`, `Selection`, `AttachmentView`, `TerminalGuard` (RAII: restores the terminal on any exit path), history restore, stable per-peer colors |
| `mod.rs` (561) | TUI event loop, key/mouse dispatch, `handle_network_event` / `apply_worker_event`, `recipients_for`, attachment path resolution |
| `render.rs` (594) | ratatui layout, message bubbles, attachment rows, mouse hit areas (`AttachmentHitArea`); tested with `TestBackend` |
| `input.rs` (502) | key handling and the slash-command parser: `/help`, `/quit` `/exit`, `/users [name [msg]]`, `/file <path>`, `/attach <path>`, `/group create\|add\|members …`. Unambiguous prefixes resolve without Tab (`/u` → `/users`, `/q` → `/quit`, `/g cr team` → `/group create team`); an unknown command falls back to help |
| `complete.rs` (354) | Tab completion for commands, peer names, groups and file paths |
| `cli.rs` (348) | `--simple` line mode, plus `prompt_username` |
| `autocomplete_tests.rs`, `unread_tests.rs` | scenario tests driving real key sequences and a real worker + temp SQLite file |

### How this crate uses `core`

`src/main.rs` declares `use mesh_core::{database, network};` instead of
`mod database; mod network;`. Because a crate-root import is visible to all descendant
modules, the ~16 `crate::database::…` and `crate::network::…` paths in `worker.rs` and
`ui/` still compile unchanged. This crate has no `rusqlite`, `serde` or `futures`
dependency: SQLite and the wire protocol are reachable only through `mesh_core`.

## Folder structure

```
cli_app/
├── Cargo.toml            # package mesh-chat (bin); version feeds the release tag
└── src/
    ├── main.rs           # args, identity, logging, task wiring, shutdown (273)
    ├── worker.rs         # Store API, outbox poll loop, retry/backoff (958)
    ├── files.rs          # downloads dir, filename sanitizing, OS open (139)
    └── ui/
        ├── mod.rs         # event loop, action dispatch, mouse handling (561)
        ├── app.rs         # App state, channels, terminal guard (1224)
        ├── input.rs       # key handling + slash-command parser (502)
        ├── complete.rs    # Tab autocomplete (354)
        ├── render.rs      # layout + TestBackend render tests (594)
        ├── cli.rs         # --simple fallback (348)
        ├── autocomplete_tests.rs   # scenario tests (129)
        └── unread_tests.rs         # scenario tests (182)
```

`make cli:run ARGS="--data-dir data/alice"` starts a second instance with its own
identity and database; `make cli:test` runs this crate's tests, `make test` the whole
workspace. Product overview and protocol details: [root README](../README.md). Engine
internals: [`core/README.md`](../core/README.md).
