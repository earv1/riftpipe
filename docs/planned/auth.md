# Auth & identity (planned)

**Status: mostly design; the passkey front door is built for device-linking**
(`PROTOCOL_VERSION` 5 — see *As built* below). The sealing layer that closes
the *outsider* threats (secret-derived topic + AEAD frames) is shipped — see
[`SECURITY.md`](../../SECURITY.md). This document is the plan for the *next*
layer: **who** a peer is, and **what** they're allowed to do — without hosting a
server or committing a secret.

> The consolidated model now lives in [`docs/security/`](../security/architecture.md)
> ([architecture](../security/architecture.md) + [user flows](../security/user-flows.md)),
> including per-client keys, epoch-key wrapping, the request-to-join flow, and the
> **general-access** dial (Restricted / Anyone-with-link Viewer / Editor). This
> file remains the device-linking + identity-provider deep-dive.

Diagram generated from [`likec4/auth.likec4`](../../likec4/auth.likec4) via
`npm run diagrams`.

![Auth planes](../diagrams/auth_planes.png)

## Goals & constraints

- **Host nothing.** No auth server in the data path. A board must keep syncing
  peer-to-peer with any identity provider offline.
- **Commit no secret.** Nothing in the repo should be sensitive. (Public
  identifiers are fine — see the PKCE note below.)
- **Use identities people already have.** Don't make users register a riftpipe
  account. Google for reach ("everyone has one"); a not-big-tech companion for
  people who'd rather not use Google.
- **Verify offline, in wasm + native.** The check runs in `core` on both the CLI
  and the browser, against pure-Rust crypto only (no `ring`, no `openssl`).
- **The data plane never changes.** Identity is just "which keypair signs
  writes"; the sealed mesh and CRDT sync are untouched.

## The shape: two planes

Split the system into a **control plane** (proving who you are and getting a
capability — this may touch a provider, and is touched *once*) and a **data
plane** (using the capability — pure P2P, offline, provider never involved).

- **Control plane / issuance.** A provider vouches for your identity, and that
  yields a **capability**: a signed token binding a role to your identity
  keypair. This is the only step that might contact an external service.
- **Data plane / verification.** Peers verify the capability **offline** against
  an embedded **root public key** — no server round-trip — and accept a write
  only if the capability authorizes it. Sync stays P2P over iroh, sealed as
  today.

The load-bearing idea: **the verifier only ever checks a signature against a
public key.** It does not care whether the root of trust is a person's
self-signed board genesis or a hosted, Google-backed issuer. So "which provider"
is a *deployment choice plugged in at the root*, not a fork in the code.

## Clearing up the "secret in the repo" fear

OAuth conflates two things:

- **`client_secret`** — genuinely sensitive, never commit. Only needed for
  *confidential* (server-side) clients. A browser or native app is a **public
  client** and uses **PKCE**, which has **no secret at all**.
- **`client_id`** — a *public identifier*, safe to commit (it's in every login
  URL by design). With PKCE, plus the redirect-URI allowlist you control at the
  provider, a committed `client_id` grants nothing an attacker can abuse.

And crucially: **verifying** a provider-signed token needs **no registration at
all** — a peer just checks it against the provider's public JWKS keys. The
one-time registration exists only to *start* a login and stamp the token's
audience. So: no secret committed, nothing hosted, and the login flow runs
entirely in the browser.

## Decision: passkeys (chosen) · Google WIP

**Chosen identity (2026-07-20): passkeys / WebAuthn.** Picked for reach and
safety-by-default — zero install (in every browser + OS), Face ID / Touch ID UX,
hardware-backed keys, and platform-handled backup/recovery (the thing users get
wrong). Verified in-core with pure-Rust `p256`/`ed25519-dalek`; no company, no
hosting, no committed secret. **Google (OIDC + PKCE)** is **WIP** — the future
real-account-gating option.

Trade-off accepted: a passkey front door needs a custom WebAuthn verifier
(`webauthn-rs` is OpenSSL-bound, native-only, so we verify the ES256/EdDSA
assertion ourselves) plus the PRF extension to protect the at-rest device key,
and its cross-device *sync* usually rides a platform credential manager
(iCloud/Google). We take that for the mass-adoption UX and recovery story. Both
front doors vouch for the same self-generated signing keypair behind one
verifier, so this is a front-door choice, not an architectural one.

### Passkeys / WebAuthn — the identity

The user authenticates with Face ID / Touch ID / a device key. The credential is
a keypair; peers verify its signatures. You are your own **relying party** (your
own app origin — e.g. the GitHub Pages domain), so there is **no third party and
no auth server**: the create/get ceremony runs entirely in the browser via
`navigator.credentials` (`web-sys` bindings), and verifying an assertion is a
local signature check any peer can do.

- **Pro:** zero setup, zero provider, best-in-class UX, self-sovereign — doubles
  as the anonymous-identity primitive (a fresh keypair, no real-world name), and
  syncs across a user's devices via their platform/password-manager passkey
  store (iCloud Keychain, Google Password Manager, 1Password, Bitwarden).
- **Con:** proves "same credential as before," not "this is alice@gmail.com,"
  and a credential is scoped to one origin (not a portable cross-app identity).
  For a personal board that's exactly what you want.
- **Crypto fit (the load-bearing bit — verified 2026-07-19):** a WebAuthn
  assertion signature is computed over exactly
  `authenticatorData ‖ SHA-256(clientDataJSON)` (W3C WebAuthn §6.3.3). We
  **require ES256 (COSE −7, P-256/ECDSA) or EdDSA (−8, Ed25519) credentials** and
  verify the assertion **in-core with the pure-Rust `p256` / `ed25519-dalek`
  crates we already pull in** — **no `openssl`, no `ring`**, so it compiles to
  `wasm32-unknown-unknown`. Two things the verifier must get right:
  1. **ES256 signatures are ASN.1 DER**, not raw `r‖s` — parse with
     `p256`'s `Signature::from_der` (don't assume a fixed 64-byte layout).
  2. Advertise `pubKeyCredParams: [-7, -8]` at credential creation so
     compliant authenticators mint ES256/EdDSA. Native **Windows Hello has
     historically preferred RS256 (−257)**, which `p256`/`ed25519-dalek` don't
     cover — accepting only −7/−8 excludes some *native* Windows Hello
     credentials (a shrinking edge: Win11's third-party passkey providers —
     1Password, Bitwarden, Google — mint ES256). A deliberate, acceptable
     exclusion; not a spec guarantee.
- **`webauthn-rs` is native-only.** It's a solid server-side RP library but its
  verification path is still **OpenSSL-bound** (issue #423 for a pure-Rust
  backend was closed unmerged), so it is **disqualifying for wasm** and must not
  go in `core`. Use it, if at all, only on the native side; the core verifier is
  our own ~small `p256`/`ed25519-dalek` check.
- **The browser ceremony** runs entirely client-side via `navigator.credentials`
  (`web-sys` has the bindings, behind `--cfg=web_sys_unstable_apis`). The
  relying party is just the page origin — a static host (GitHub Pages) needs no
  auth server. A credential is bound to that origin (`rpIdHash`), so it can't be
  asserted from a different domain.

### Google (OIDC + PKCE) — optional, for real accounts only

Only when a board must be gated to real accounts (e.g. only `@company.com`).
Public `client_id` (committed, no secret), login runs in the browser, and peers
verify the ID token **offline against Google's JWKS**.

- **Cost:** one ~5-minute, one-time OAuth-app registration for the committable
  `client_id` + redirect allowlist. Not hosting, not a secret, not per-user.
- **Caveat:** Google signs **RS256** (pure-Rust `rsa` crate — heavier than
  Ed25519 but wasm-fine).

- **Caveat — portability:** a passkey is bound to one origin, so it authenticates
  *for this app*, not as an identity the user carries across apps. That's an
  accepted limitation of the passkey choice; the device-linking model doesn't
  need cross-app identity, and other providers can be added later behind the same
  verifier if it's ever wanted.

### Other providers (later, if wanted)

Additional roots plugged into the same verifier — no new machinery — should the
need arise: **GitLab OIDC** (a real-account provider that isn't Google/Microsoft,
same committable-`client_id` shape) or **IndieAuth** (your-own-domain identity,
though it's an OAuth redirect rather than a local signature check).

## The capability token: Biscuit

For the signed, offline-verifiable capability, use **Biscuit**
([`biscuit-auth`](https://crates.io/crates/biscuit-auth)):

- Pure-Rust crypto (`ed25519-dalek` + `p256`), **no `ring`** — compiles to
  `wasm32-unknown-unknown`; there's an official `biscuit-wasm` too.
- A central **root keypair** signs tokens; **any peer verifies offline** against
  the root public key.
- Roles ride as **Datalog** facts/checks (e.g. a check that the token grants
  `write` on `board:X`).
- **Offline attenuation** — a holder can *narrow* their own token (add an
  expiry, scope it to one board, sub-delegate) without contacting the issuer.
  This is what makes "admin delegates, holder restricts" work in a leaderless
  mesh, and is why Biscuit beats a plain signed JWT here.

A plain **EdDSA-signed token** (`ed25519-dalek`, or `jsonwebtoken` v11's
ring-free `rust_crypto` backend, or PASETO) is a fine *v1* if attenuation isn't
needed yet — but adopting Biscuit's format up front avoids a migration.

## How it plugs into riftpipe

- **Identity keypair.** Each peer already persists one (the iroh key,
  `riftpipe:iroh_sk`). Prefer a *separate* app-level signing key so the
  board-author identity isn't linkable to the relay-visible EndpointId (better
  anonymity). The passkey/Google flow vouches for *this* key.
- **Capability lives in the tree.** The Biscuit is just a signed file that syncs
  like any other (dot-pathed if it should stay local, or shared if peers need to
  see each other's caps).
- **Verification hook.** `core::sync::Syncer::apply` gains a check: a write is
  accepted only if it's signed by a key whose capability (verified against the
  root) authorizes that path/role. This is the same seam the LWW-freeze and
  origin-replace abuses in `SECURITY.md` are exploited through, so it's exactly
  where the fix belongs.
- **Membership / roles / devices.** A signed, append-only log (genesis =
  self-signed board creator, or the hosted root) records add/remove/delegate for
  both *people* and *devices* — an identity is a set of device keys, and each is
  a signed entry. Replicated like any file; peers verify signatures on apply.
- **Revocation.** Short capability TTLs plus an optional signed revocation list
  (gossiped like any file). Per-person *read* revocation is **shipped** via
  seal-key (epoch) rotation — see
  [`docs/security/architecture.md`](../security/architecture.md#granting--revoking-access);
  "New board" (new secret ⇒ new link) remains the blunt version for open
  boards.

## Device linking & recovery

An identity is **not one key — it's a set of device keys.** A passkey is
origin-bound and device-resident, and the app-level signing key it gates lives
in local storage; neither transfers automatically. So a second device needs to
be *linked*, and we do it the secure way — **per-device keys + a signed
delegation**, never by copying a private key between devices.

### Linking a new device (both devices present)

1. **New device generates its own** signing keypair + passkey for the app
   origin. It has a fresh key but **zero authority** on any board.
2. **New device shows its public key out-of-band** — a QR code (or short
   numeric/emoji code) carrying its pubkey + a nonce.
3. **Original device scans/confirms it.** This is the security crux and the
   reason both devices must be present: the QR/short-code binds the new key to a
   *physical action by someone who already controls an authorized device* —
   without it, anyone on the mesh could ask to be authorized.
4. **Original device signs a delegation** — "new pubkey is a device of identity
   I, role R" — and appends it to the signed device/membership log.
5. **It replicates over the mesh** like any other data; every peer now accepts
   the new device's writes, transitively vouched by the original.

This is the Signal/WhatsApp "scan the QR to link a device" flow and Matrix's SAS
(compare the short code) — familiar UX, and the transport is already built (the
two devices link over the existing iroh mesh, or a purely local QR scan with no
network at all).

**Payoff — single-device revocation for free.** Because each device has its own
key, losing one device means appending a signed "remove device N" from any other
device; every other device keeps working and the lost one is locked out of
future writes. A shared/copied key can't do this.

### As built (protocol v5)

Passkey device-linking shipped as a variant of the flow above where the
**passkey** is the out-of-band binding, so there's no QR step and no approve
click. Decisions:

1. **Passkeys are optional when claiming.** "Claim board" stays; "🔑 Claim with
   passkey" sits next to it and an owner without one gets "🔑 Add passkey" —
   passkeys don't work on IP origins, Windows Hello mints RS256, and older
   WebKit lacks `getPublicKey()`.
2. **Two appended `TrustEntry` variants** (`core::identity`): `Passkey { cred,
   role, by, nonce, sig }` (an Admin registers a credential, Ed25519-signed) and
   `PasskeyLink { device, cred_id, nonce, assertion }` (a device joins, vouched
   for by a WebAuthn assertion whose challenge is
   `blake3(postcard(("riftpipe-passkey-link-v1", board, founder, device, nonce)))`,
   `board` = the gossip topic, bound via `TrustLog::set_board`).
   Every peer verifies offline (`core::passkey::PasskeyCredential::verify`):
   `rpIdHash`, the UP flag, `type == webauthn.get`, the challenge, and the
   ES256/EdDSA signature. The board in the challenge scopes it to one board, even
   across boards one browser founded with the same passkey. Links dedupe by
   `(device, cred_id, nonce)` — ES256 signatures are malleable.
3. **No proof-of-possession at registration** — one prompt at claim, not two;
   only an Admin can register, and an Admin can already grant anyone.
4. **A passkey-linked device is an Admin** (the role in the registration; the
   UI always registers Admin). A passkey speaks only while its registrant is
   still an Admin.
5. **RP ID = `location.hostname`** (`earv1.github.io` on Pages, `localhost` in
   tests); IP origins are unsupported and the buttons are hidden there. The
   credential's public data is kept in `localStorage["riftpipe:passkey"]` and
   reused, so there's one passkey per RP ID, not per board.
6. **The public key comes from `response.getPublicKey()` (SPKI DER)**, parsed
   with fixed DER prefixes in core (`PasskeyCredential::from_spki`) — no
   CBOR/COSE parser.
7. **The ceremony lives in the generic `riftpipe-web` crate**
   (`web/src/security/passkey.rs`, `#[wasm_bindgen(inline_js)]` over
   `navigator.credentials`: `passkeySupported` / `claimWithPasskey` /
   `linkWithPasskey`); the kanban app only renders buttons.
8. **Read access after linking:** the device broadcasts its `PasskeyLink`, then
   its read request; any online Admin's `maintain()` wraps it into the current
   epoch — an Admin holding the epoch key must be online, as after an approve.
9. **`PROTOCOL_VERSION` 4 → 5.** A v4 peer skips `Trust` frames carrying the
   new variants, so it never authorizes a passkey-linked device; the bump
   surfaces the mismatch (indexes pinned in `core::sync::wire_compat`).

Proved end to end by `projects/kanban/e2e/passkey-link.mjs` (in
`run-browser-auth.sh`, CDP virtual authenticators). Not built: passkey
revocation, attestation, the QR variant, a CLI ceremony, and PRF protection of
the at-rest device seed.

### Linking ≠ recovery (decide recovery up front)

- **Linking** adds a device *while you have* an authorized one — above.
- **Recovery** is regaining access with *zero* devices (lost/wiped). Linking
  can't help — there's no device left to vouch. This needs a **separate**
  mechanism: an offline **recovery key** (a keypair whose seed phrase the user
  backs up) recorded as an authorized device at setup, or **social recovery** (a
  trusted contact re-vouches you). Without one, losing your last device loses the
  identity — correct by design (nobody can impersonate you), but you'd
  re-provision as a fresh identity and be re-authorized.

Both are just more signed entries in the same device/membership log — no new
machinery beyond the verification seam.

## Build order

1. **Signing** — peers sign writes with an app-level keypair; receivers verify.
   Kills the forge/freeze/replace insider abuses on a flat membership. No
   provider, no roles yet. *This rung is independent of every provider choice —
   build it first.*
2. **Capabilities** — introduce Biscuit; verify offline against a root key;
   root = self-signed genesis to start (pure P2P, zero infra).
3. **Identity front door** — wire passkeys (then Google/PKCE) so a real or
   self-sovereign identity vouches for the signing key. *Passkeys: done for
   device linking* (`PROTOCOL_VERSION` 5, *As built* above); Google not built.
4. **Membership + roles + device linking** — the signed log; role-gated writes;
   invite-based onboarding (single-use tokens, à la `@localfirst/auth`'s Seitan
   pattern); per-device keys with QR/short-code linking + single-device
   revocation; a recovery-key path for the zero-devices case.
5. ~~**Read revocation** — seal-key rotation on removal.~~ **Shipped** —
   `core::epoch::EpochBook`; see
   [`docs/security/architecture.md`](../security/architecture.md).

## Alternatives considered (and why not)

- **Self-hosted IdP (Keycloak/Ory/Zitadel) or a custom `openidconnect` issuer** —
  rejected: violates "host nothing." (A custom issuer minting Biscuits is viable
  *if* we ever accept running one service, but it's not the default.)
- **Macaroons** — rejected: chain HMAC caveats, so every verifier needs the
  shared signing secret — any peer could mint tokens. Biscuit's public-key model
  is the correct P2P shape. (The Rust `macaroon` crate is also unaudited.)
- **UCAN (Rust `rs-ucan`)** — conceptually ideal (DID delegation, offline
  verify) but the Rust implementation is WIP/unaudited and the spec is still
  stabilizing; too much integration risk today. Revisit as it matures.
- **`@localfirst/auth`** — JS-only, not usable from the Rust core; kept as a
  *design reference* for the invite→verify membership pattern.

## Open questions

- App-level signing key vs. reusing the iroh key — decide the anonymity/simplicity
  trade.
- Where the capability + membership log live in the tree, and their sync/verify
  rules (a new `Kind` in the strategy layer, or a `core::sync` resource kind?).
- ~~Whether to gate *reads* at all in v1~~ — **answered**: only in Restricted
  mode (content sealed under epoch keys). The general-access dial (protocol v7)
  makes the mode an Admin-signed choice: Anyone-with-link **Viewer** gates
  writes only (the link remains the read capability, only trust-log members
  write), and Editor gates neither — as does an unclaimed board.
