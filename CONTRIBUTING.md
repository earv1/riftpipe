# Contributing

riftpipe is a one-person, experimental project. Issues are welcome. For anything bigger than a small fix, open an
issue to discuss it before you write a pull request. There's no compatibility promise before 1.0: any release may
change the wire protocol or the on-disk formats.

## Build and test

You need a recent stable Rust, [cargo-nextest](https://nexte.st) and `iroh-relay`:

```sh
cargo install iroh-relay --version 1.5.0 --features server --locked
cargo build --bin riftpipe
deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --workspace
```

`deploy/ci/hermetic-net.sh` starts a local iroh relay and a local pkarr relay, so the networking tests never touch
public relays. Use `cargo nextest`, not `cargo test`: `.config/nextest.toml` skips the slow and real-network tests.
GitHub Actions (`.github/workflows/ci.yml`) runs the same set on every pull request.

`web/` (the browser/wasm crate) is outside the Cargo workspace. Check it with
`cd web && cargo check --target wasm32-unknown-unknown --tests`.

The rest of `deploy/`, and `docs/ci.md`, are the maintainer's own CI and deploy tooling for a private server. You
don't need them.

## Pull requests

Pull requests are squash-merged: each one lands on `main` as a single commit, titled with the PR title and
described by the PR body, so write those as the commit message you want in the history. `main` keeps a linear
history (no merge commits, no force pushes). Your branch can have as many commits as you like; it is deleted after
the merge.

## Licensing

By contributing you agree that your contribution is licensed `MIT OR Apache-2.0`, with no additional terms or
conditions. (riftboard, now at [github.com/earv1/riftboard](https://github.com/earv1/riftboard), is `AGPL-3.0-only` —
see that repo's own CONTRIBUTING.md.)

## Security

Don't report a vulnerability in a public issue. See [SECURITY.md](SECURITY.md).
