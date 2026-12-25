# dit

Git-shaped version control for DAW project folders (currently supporting Ableton Live `.als` sets), with content-addressed storage, branching, 3-way track-level merge/rebase, bare folder remotes, an open HTTP hub protocol (`/api/dit/v1`), a headless daemon (`ditd`), and a WebAssembly reader (`@backshelf/dit-wasm`).

> **Note:** Most of the code in this repository was written by an AI model under human direction and review.

## License

Licensed under the [Apache License, Version 2.0](LICENSE). See [NOTICE](NOTICE).

## Workspace layout

- `crates/dit-core` — DAW-agnostic object store, repo model, diffs, 3-way merge/rebase, `FolderRemote`, and `HttpRemote` (`/api/dit/v1`).
- `crates/dit-daw-ableton` — Ableton Live `.als` codec/parser and Live Control Surface script (`script/`).
- `crates/dit-daws` — DAW registry and cross-DAW contract suite.
- `crates/dit-ipc` — Local IPC socket/named-pipe protocol between `dit` and `ditd` (or desktop hosts).
- `crates/dit-daemon` — Generic daemon core (`DaemonHooks`, folder discovery, watcher, segment tracker) and headless `ditd` binary.
- `crates/dit-cli` — Generic `dit` CLI with git-style external subcommand dispatch (`dit <ext>` → `dit-<ext>`).
- `crates/dit-wasm` — `wasm32-unknown-unknown` `cdylib` (`dit.wasm`).
- `crates/dit-conformance` — Black-box HTTP hub protocol conformance test runner (`dit-conformance`).
- `packages/wasm` — Standalone TypeScript/Bun host package (`@backshelf/dit-wasm`) wrapping `dit.wasm`.
- `docs/protocol.md` — Normative storage, folder-remote, HTTP hub (`/api/dit/v1`), and `dit-ipc` specification.

## Quickstart

### Build and test Rust crates

```bash
cargo test --workspace
cargo build --bin dit --bin ditd --bin dit-conformance
```

### Track a DAW project locally

```bash
cd "/path/to/My Song Project"
dit init
dit status
dit commit -m "Arrange chorus"
dit log
```

### Back up to a bare folder remote (local drive, NAS, or synced folder)

```bash
dit remote add /Volumes/StudioBackup/my-song.dit
dit push
dit clone /Volumes/StudioBackup/my-song.dit "/path/to/My Song Clone Project"
```

### Run the headless daemon (`ditd`)

```bash
ditd
```

`ditd` watches registered repositories, records saves, and serves local `dit` CLI requests over `dit-ipc`.

### Connect to an HTTP hub

Any server implementing [`docs/protocol.md`](docs/protocol.md) (`/api/dit/v1/*` with `X-Dit-Protocol-Version: 1`) works as a remote. Sign in with `dit login`, then either clone an existing hub repository with `dit clone` or bind a local repository through your hub integration before running standalone `dit push`:

```bash
dit login https://hub.example.com
dit clone https://hub.example.com/repos/<id> "/path/to/My Song Project"
dit push
```

Verify a hub implementation against the protocol with `dit-conformance`:

```bash
dit-conformance https://hub.example.com --token-file /path/to/token.txt
```

### HTTPS

Remote hubs over the network must use `https://`. `dit` verifies TLS certificates against the operating system trust store (`rustls` + platform verifier). Self-hosted hubs on a private CA should install their root CA into the OS trust store; plain `http://` is permitted only for loopback addresses (`127.0.0.1`, `[::1]`, `localhost`) during local development.

### Install `@backshelf/dit-wasm`

Each tagged release attaches a prebuilt tarball (`dit-wasm-<version>.tgz`) containing `pkg/dit.wasm`, `src/wasm.ts`, and `src/test-pack.ts`:

```bash
bun add https://github.com/backshelf/dit/releases/download/v0.1.0/dit-wasm-0.1.0.tgz
```

### Build and test `@backshelf/dit-wasm`

Requires `wasm-opt` (Binaryen 116+) and Bun:

```bash
cd packages/wasm
bun install
bun run build
bun test
```
