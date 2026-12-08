# cli_app — mesh-chat terminal frontend

The terminal app: a ratatui TUI plus a `--simple` line-by-line mode. One of two
frontends over the shared engine in [`core`](../core/README.md).

## Description

`cli_app/` is the binary package (`name = "mesh-chat"`, so `make cli:build` produces
`target/release/mesh-chat`). It is the **original** frontend and the release artifact
that `scripts/release.sh` publishes; its `version = "0.1.0"` is the source of the
`v<version>` tag.

After the engine was extracted into `mesh-core`, this crate holds only:

- argument parsing and process wiring (`src/main.rs`, 190 lines),
- the terminal UI: state, rendering, input, completion (`src/ui/`).

Everything that talks to libp2p, SQLite or the filesystem lives in
[`core`](../core/README.md): `network`, `database`, `worker`, `files`, `identity`,
`logging` — and, since the desktop app was added, `session`.

- **Size:** 9 files, ~4.1k lines. **54 unit tests** (`make cli:test`), including two
  end-to-end scenario suites for autocomplete and unread markers.
- **Dependencies:** `mesh-core`, `tokio`, `libp2p`, `uuid`, `tracing`, `ratatui`,
  `crossterm`, `ratatui-textarea`, `indexmap`, `time`, plus `tempfile` for tests. All
  declared once in `[workspace.dependencies]`. No `rusqlite`, `serde`, `serde_json`,
  `futures` or `tracing-subscriber`: this crate cannot reach the database directly.
- **Two UIs, chosen by flag:** full-screen TUI by default, `--simple` for a plain prompt.
  There is no automatic fallback — the TUI needs a real terminal (alternate screen, raw
  mode).
- **Runtime files** live in `--data-dir DIR` (default `data`, relative to the process
  working directory): `identity.key` (ed25519, `0600`), `chat.db`, `chat.log`,
  `downloads/`.

## High level architecture

```
┌──────────────────────────┐        ┌─────────────────────────────┐
│  cli_app/src/ui/         │        │  mesh-core                  │
│  app.rs   state + guard  │ Action │  ┌───────────────────────┐  │
│  input.rs keys, commands │───────▶│  │ session (web_app only)│  │
│  render.rs ratatui       │        │  └───────────────────────┘  │
│  mod.rs   event loop     │◀───────│  network · NetworkEvent     │
│  complete.rs Tab         │ events │  worker  · Store, outbox    │
│  cli.rs   --simple       │        │  database · files · identity│
└──────────────────────────┘        └─────────────────────────────┘
```

**The TUI drives `worker::Store` and the network channels directly** — it predates
`core::session`, which was written for the desktop app. Both paths produce identical
behaviour; the migration of the TUI onto `Session` is a separate step (see
[Refactor.md](../Refactor.md)).

### Startup wiring (`src/main.rs`)

1. Parse `--data-dir DIR`, `--simple`, `-h|--help`; create the data directory.
2. `mesh_core::logging::init_logging(data/chat.log)` — `tracing` goes to the log file, so
   the TUI keeps stdout.
3. `ui::cli::prompt_username()` before the terminal is taken over.
4. `mesh_core::identity::load_or_create_identity(data/identity.key)` — the key file is
   authoritative for the `PeerId`, and `write_new_private` creates it `0600` in one step.
5. `mesh_core::network::spawn(...)` → `NetworkHandle { peer_id, task }`.
6. `mesh_core::worker::Store::spawn(chat.db, data_dir, peer_id, username, command_tx)` →
   the worker task is the only holder of the SQLite connection.
7. A relay task mirrors every `NetworkEvent` into `store.observe_network_event()` *before*
   forwarding it to the UI, so presence flushes the outbox while the same event repaints.
8. `ui::run` (TUI) or `ui::cli::run` (`--simple`); on exit `NetworkCommand::Shutdown`,
   `store.shutdown()`, and each task gets a 2 s timeout.

### `ui/` — everything the user sees

| File | Role |
|---|---|
| `app.rs` (1224) | `App` state, `Peer`, `Group`, `ChatLine`, `Selection`, `TerminalGuard` (RAII, restores the terminal on any exit path), `apply_history`, `color_for`, `make_message`, stable per-peer colours |
| `mod.rs` (561) | TUI event loop, key/mouse dispatch, `handle_network_event` / `apply_worker_event`, `recipients_for`, `send_message`, attachment path resolution |
| `render.rs` (594) | ratatui layout, message bubbles, attachment rows, mouse hit areas (`AttachmentHitArea`); tested with `TestBackend` |
| `input.rs` (502) | key handling and the slash-command parser: `/help`, `/quit` `/exit`, `/users [name [msg]]`, `/file <path>`, `/attach <path>`, `/group create\|add\|members …`. Unambiguous prefixes resolve without Tab (`/u` → `/users`, `/q` → `/quit`, `/g cr team` → `/group create team`); an unknown command falls back to help |
| `complete.rs` (354) | Tab completion for commands, peer names, groups and file paths |
| `cli.rs` (348) | `--simple` line mode, plus `prompt_username` |
| `autocomplete_tests.rs`, `unread_tests.rs` | scenario tests driving real key sequences and a real worker + temp SQLite file |

Attachments are DM-only: `input.rs` rejects `/file` outside a `dm:` conversation, the size
cap is `files::MAX_ATTACHMENT_BYTES` (15 MB), and received files land in
`data/downloads/<YYYYMMDD>_<username>_<filename>`.

### How this crate uses `core`

`src/main.rs` declares

```rust
use mesh_core::{database, files, identity, logging, network, worker};
```

instead of `mod …;`. Because a crate-root import is visible to every descendant module, the
`crate::database::…`, `crate::network::…`, `crate::worker::…` and `crate::files::…` paths
in `ui/` compile unchanged.

## Folder structure

```
cli_app/
├── Cargo.toml            # package mesh-chat (bin); version feeds the release tag
└── src/
    ├── main.rs           # args, wiring, shutdown (190)
    └── ui/
        ├── mod.rs         # event loop, action dispatch, mouse handling (561)
        ├── app.rs         # App state, terminal guard, history restore (1224)
        ├── input.rs       # key handling + slash-command parser (502)
        ├── complete.rs    # Tab autocomplete (354)
        ├── render.rs      # layout + TestBackend render tests (594)
        ├── cli.rs         # --simple mode (348)
        ├── autocomplete_tests.rs   # scenario tests (129)
        └── unread_tests.rs         # scenario tests (182)
```

`make cli:run ARGS="--data-dir data/alice"` starts a second instance with its own identity
and database; `make cli:test` runs this crate's tests, `make test` the default members.
Engine internals: [`core/README.md`](../core/README.md). The desktop frontend:
[`web_app/README.md`](../web_app/README.md).
