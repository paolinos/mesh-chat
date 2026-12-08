# Namespaced targets use an escaped colon in the rule ("cli\:build") and are
# invoked normally: make cli:build. The escape is also required inside .PHONY,
# otherwise a file named "cli:build" would make the target look up to date.

.PHONY: build run test fmt clippy dist release push-release \
	cli\:build cli\:run cli\:test cli\:fmt cli\:clippy \
	core\:build core\:test core\:fmt core\:clippy \
	build-linux-x64 build-linux-arm64 build-macos-x64 build-macos-arm64 \
	build-windows-x64 build-windows-arm64

# --------------------------------------------------------------------------
# cli_app (package mesh-chat)
# --------------------------------------------------------------------------

# Optimized build for the current host (target/release/mesh-chat).
cli\:build:
	cargo build --release --locked -p mesh-chat

# TUI. Extra flags: make cli:run ARGS="--simple --data-dir data/alice"
cli\:run:
	cargo run --locked -p mesh-chat -- $(ARGS)

# Tests for the terminal app only; "make test" covers both crates.
cli\:test:
	cargo test --all-targets --locked -p mesh-chat

cli\:fmt:
	cargo fmt -p mesh-chat

cli\:clippy:
	cargo clippy --all-targets --locked -p mesh-chat -- -D warnings

# --------------------------------------------------------------------------
# core (package mesh-core: network + database library)
# --------------------------------------------------------------------------

# Library only: there is no binary, so no "core:run".
core\:build:
	cargo build --release --locked -p mesh-core

core\:test:
	cargo test --all-targets --locked -p mesh-core

core\:fmt:
	cargo fmt -p mesh-core

core\:clippy:
	cargo clippy --all-targets --locked -p mesh-core -- -D warnings

# --------------------------------------------------------------------------
# Workspace-wide (every member: cli_app, core, ...)
# --------------------------------------------------------------------------

build: cli\:build

run: cli\:run

test:
	cargo test --all-targets --locked

fmt:
	cargo fmt --all

clippy:
	cargo clippy --all-targets --locked -- -D warnings

# Single cross-target builds (delegated to the release script so toolchain
# setup, ZIP naming and host checks stay in one place).
build-linux-x64:
	./scripts/release.sh --no-push --only linux-x64

build-linux-arm64:
	./scripts/release.sh --no-push --only linux-arm64

build-macos-x64:
	./scripts/release.sh --no-push --only macos-x64

build-macos-arm64:
	./scripts/release.sh --no-push --only macos-arm64

build-windows-x64:
	./scripts/release.sh --no-push --only windows-x64

build-windows-arm64:
	./scripts/release.sh --no-push --only windows-arm64

# Build everything this host can produce and write dist/*.zip.
dist:
	./scripts/release.sh --no-push

# Build on this host, then publish if all six archives are present.
release:
	./scripts/release.sh

# Publish already-built dist/*.zip without rebuilding.
push-release:
	./scripts/release.sh --push-only
