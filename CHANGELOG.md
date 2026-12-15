# Changelog

All notable changes to riftpipe are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). riftpipe makes no compatibility promise before 1.0: any
release may change the wire protocol or the on-disk formats.

## [Unreleased]

### Changed
- riftboard (`projects/kanban`) moved to its own repo, github.com/earv1/riftboard (AGPL-3.0-only). The gate keeps
  the rust and release lanes; the periodic tier runs riftboard's e2e suite against trunk.

## [0.1.0] - 2026-12-14

First tagged release, and the first under an open-source license.

### Highlights
- `share`/`join` a file or a folder, and `connect` a folder to a gossip mesh of native and browser peers, over iroh
  QUIC: end-to-end encrypted, with the secret in the ticket.
- Text merges as an eg-walker CRDT (diamond-types); binaries sync by rsync block diff (last writer wins); per-file
  algorithms from `riftpipe.toml` for `share`/`join`.
- `--memory` mode, the `--pipe` JSON-lines protocol and the Neovim bridge, reconnection with catch-up.
- Restricted folders: per-device access, epoch keys and revocation.
- The `riftpipe-core` (CRDT and wire encoding) and `riftpipe-web` (browser/wasm) crates.

### Added
- Release binaries for macOS (arm64, x86_64) and Linux (x86_64, arm64), built by GitHub Actions on each `v*` tag.
- GitHub Actions CI: the Rust tests under a local iroh relay and pkarr relay (`deploy/ci/hermetic-net.sh`), the
  Deno tests, and a wasm check of `web/`.
- CONTRIBUTING.md and this changelog.

### Changed
- License: riftpipe is `MIT OR Apache-2.0` (was Elastic-2.0); `projects/kanban` is `AGPL-3.0-only`.
- Security issues are reported through GitHub private vulnerability reporting (SECURITY.md), not public issues.
