# Security model — architecture

The single reference for riftpipe's security **architecture**: the keys, the
capabilities, and how access is granted, restricted, and revoked. Companion docs:

- [`user-flows.md`](user-flows.md) — the same model as step-by-step user flows.
- [`../../SECURITY.md`](../../SECURITY.md) — what's *shipped today* (honest state).
- [`../planned/auth.md`](../planned/auth.md) — the device-linking auth deep-dive.

Diagrams are generated from [`likec4/security-model.likec4`](../../likec4/security-model.likec4)
via `npm run diagrams` — edit the model, not the images.

> **Status.** *Shipped:* the sealed mesh (secret-derived topic + AEAD frames,
> `PROTOCOL_VERSION` 2), `core::identity` (device keys + signed trust log),
> per-client encryption keys (`core::keywrap`), epoch-key wrapping
> (`core::epoch::EpochBook`), request-to-join, read-revocation by epoch
> rotation (`PROTOCOL_VERSION` 4), passkey device-linking
> (`PROTOCOL_VERSION` 5), and the general-access dial — Restricted /
> Anyone-with-link **Viewer** / Editor on a claimed board (`PROTOCOL_VERSION` 7).
> This doc describes the whole model; each section flags what is built vs planned.

![Security architecture](../diagrams/security_architecture.png)

## Two capabilities, kept separate

Everything reduces to two independent capabilities. Keeping them separate is what
makes "anyone can view, only some can edit" and "remove one person" both express.

- **READ** — the ability to *decrypt* board content. It's holding the current
  **epoch key** (below). You get it either from the **share link** (open modes)
  or by being **wrapped in** (restricted mode).
- **WRITE** — the ability to make changes *other peers accept*. It's gated either
  by **epoch-key possession** (open-editor mode — sealing is the gate, today's
  model) or by a **trust-log signature** (member mode — per-client signing keys).

## The pieces

### Share link — the read capability + the door (shipped)

The link's URL fragment carries a 32-byte **secret** (+ the host address). It
does two jobs: it **blinds the topic** (`topic = H(secret)`, so a stranger who
only learns the host's public key can't find the board), and in the open access
modes it *is* the read capability (it derives the content key). The fragment
never reaches a server. See `SECURITY.md` for the shipped detail.

### Per-client keys — identity + wrap target (shipped)

Each client (a device) holds its own keypair — never copied between devices:

- an **Ed25519 signing key** — its identity and **write authority** (shipped as
  `core::identity`);
- an **X25519 encryption key** — a **wrap target**, so the content key can be
  encrypted *to* it (shipped as `core::keywrap`; the basis of read-revocation).

An *identity* is the **set** of a person's device keys. Because each device signs
with its own key, a lost device is revoked on its own without touching the rest.

### Trust log — write authority + membership (shipped)

An append-only log of **signed** entries — a self-signed **genesis** (the founder
= permanent Admin), **grants**, and **revokes** — replicated like any file and
verified on apply. It answers "is this key an authorized writer, and in what
**role**?" Two roles: **Admin** (may grant, revoke, approve, rotate, set access)
and **Member** (read/write only). Out-of-order entries are buffered and resolve to
a fixpoint (`core::identity::TrustLog`). This governs **WRITE** and membership.

### Epoch keys — the read capability, rotatable (shipped)

The symmetric **content key** that seals board frames a second time on a
**Restricted** board, inside the outer board-secret seal (`MeshMsg::Sealed`).
Unlike a single link-derived secret, it **rotates**: any online Admin whose
latest epoch still wraps a now-revoked device mints a new epoch key and
**wraps it to each still-authorized client's encryption key**
(`MeshMsg::Epoch`, Admin-signed; one small blob each). The removed client
isn't wrapped in, so it can't derive the new key — everything from that epoch
on is opaque to it. Any online Admin also **auto add-wraps** an authorized
device it has a key for but that isn't in the latest epoch yet, without a
rotation — this is what makes a grant/approval deliver read access, not just
write access. Naive O(members) wrapping is the right choice at riftpipe's
scale (TreeKEM/BeeKEM is overkill until boards are large). This is what makes
**read-revocation** real.

### Sealed gossip mesh — the data plane (shipped)

`topic = H(secret)`, every frame AEAD-sealed under the board secret; on a
**Restricted** board, content is sealed a second time under the current
epoch key. Synced P2P over iroh — no server in the data path; the n0 relay
only ever sees connection
metadata and ciphertext.

## General access — the Google-Docs-style dial (shipped, protocol v7)

An **Admin-signed** board setting (`TrustEntry::Access`, one more signed
trust-log entry) picks how open a claimed board is. It's the familiar Google
Docs "General access" control, expressed through the read/write split:

| Mode | Read (epoch key) | Write | Status |
|---|---|---|---|
| **Restricted** | only clients wrapped in (request-to-join) | trust-log members only | shipped (`--restricted` / claimed) |
| **Anyone-with-link — Viewer** | anyone with the link | trust-log members only | shipped (`--access viewer` / Share dialog) |
| **Anyone-with-link — Editor** | anyone with the link | anyone with the link | shipped — the unclaimed-board default |

Editor can now also be chosen on a claimed board (`--access editor` / Share
dialog): the trust log, members and epochs stay, but the link carries write too.

`core::epoch::board_mode(trust, claimed_hint)` is the one switch both drivers
(native `TreePeer`, browser `Auth`) compute their `mode()` from: `LinkEditor`
until the board has a founder (unless the caller already knows it's claimed),
then the winning Admin-signed `Access` entry — largest `(clock, by, nonce)` among
entries whose signer is an Admin right now —
defaulting to `Restricted`. Every content message then goes through one write
gate, `AccessMode::admit(msg, writer) -> Apply | ReadOnly | Drop`: Editor
applies anything authentic; a member's signed write applies in every mode; on
Viewer a non-member's `Hello`/`ScopedHello`/`Resync` or image `StratAdvert` is
`ReadOnly` — answered via `Syncer::receive_untrusted_read` without trusting its
claimed state — and everything else it sends is dropped. Viewer content travels as `SignedSync`
under the link-derived outer seal (no second key, no content-wire change);
Restricted seals it under the epoch key. Entering Restricted from a link mode
rotates the epoch, and housekeeping (rotate on revoke, wrap on grant) runs in
every claimed mode. A member that missed a switch and still writes in the old
format is sent the winning entry again (`AccessResend`).

## Granting & revoking access

- **Change general access** (shipped): an Admin moves the dial (kanban Share →
  General access, `connect --accept --access <mode>`, or `riftpipe access <dir>
  <mode>` on a running peer) → a signed `Access` entry → every peer switches
  mode and re-sends its state in the new format; switching to Restricted from
  Viewer/Editor also rotates the epoch key.
- **Add your own device by passkey** (shipped): the owner registers a passkey
  at claim; another device asserts it and every peer verifies offline — no
  approve click (`core::identity` `Passkey`/`PasskeyLink`; `SECURITY.md` →
  *Passkey device linking*).
- **Add your own device** — co-present, high assurance (planned): the new
  device shows its pubkey out-of-band (QR / short code), an Admin confirms and
  signs a grant + wraps the current epoch key. (`user-flows.md` → *Link a device*.)
- **Add another person** — asynchronous, à la Google Docs: they open the link and
  broadcast a signed **join request**; an Admin approves (grant + wrap) whenever
  next online. Identity assurance is a spectrum — self-asserted name → out-of-band
  confirm → optional provider-verified token. (`user-flows.md` → *Request access*.)
- **Revoke write** — *easy, shipped mechanism*: an Admin signs a `Revoke`; every
  peer that has it rejects that key's future writes locally (no coordinator).
  Eventually-consistent — a partitioned peer keeps accepting until the revoke
  reaches it, and already-accepted writes stay in history.
- **Revoke read** — *shipped*: any online Admin whose latest epoch still wraps
  a now-revoked device rotates to a new epoch key wrapped to the remaining
  clients only. Past content the removed party already decrypted is
  unrecoverable (true everywhere).
- **Persistence** — raw epoch keys are **never** written anywhere; only
  verified announces are persisted (wraps are ciphertext to their recipients)
  and re-opened with the device seed. The browser keeps them, and the trust
  log, per board: `localStorage["riftpipe:epochs:<topic>"]` and
  `["riftpipe:trust:v2:<topic>"]`, so opening another board never overwrites
  (and so never unlocks) a claimed one; native restricted peers keep the same
  two (trust log + verified announces) per board in
  `<dir>/.riftpipe-sync/<hex topic>/auth.state` (see `SECURITY.md` → *Local
  state*).
- **Browser files are per board** — OPFS is one per origin, so each board's
  synced tree lives in `.boards/<topic>/` and a claimed board's files can never
  be primed or pushed into another board. A pre-scoping tree at the OPFS root
  is handled once on upgrade (decision stored in `riftpipe:legacy-root`): it is
  adopted only where no other device's claim was ever seen here (the hosted
  board when the legacy trust log is absent or founded by this device; the
  opened board when there is no legacy log at all); otherwise it is moved to
  `.legacy-root/`, kept as is but never synced, adopted, or wiped.

## What the relay / an outsider sees

- **Outsider (no link):** cannot derive the topic (`H(secret)`) — can't find or
  join the board. If they somehow reach the swarm, frames are AEAD ciphertext.
- **n0 relay:** connection metadata (which endpoints talk, when) and sealed
  ciphertext only — never content or the topic seed.
- **Revoked member:** stays a gossip member — still opens `Presence`/
  `Version`/the trust log (including its own `Revoke`)/`Request`s/`Epoch`
  announces, so it learns device ids and wrap counts but not the keys. Its
  own writes are rejected everywhere immediately (once the revoke
  propagates); its late **text** edits that a member accepted and re-sent are
  removed by the revoking device
  (SECURITY.md §"Late edits from a revoked device"); it can't open content
  sealed under the new epoch, but during
  the propagation window still reads content sealed by a remaining member
  who hasn't seen the revoke yet (inherent to eventual consistency). A member
  that has seen the revoke but not the new epoch holds its writes instead of
  sealing under an epoch that still wraps the revoked device, and sends them
  once the new epoch arrives. It keeps only what it already saw.

## Deliberately deferred

- **Concurrent-admin conflict resolution** (A revokes B while B revokes A) — v1
  merges by set-union, not a canonical order.
- **TreeKEM-style O(log n) rotation** — unneeded at our scale.
- **Provider-verified identity** (Google token in a join request) — an
  optional add-on, never required; see `auth.md`.
- **Passkey revocation** — a registered passkey keeps linking devices while its
  registrant is an Admin; there's no entry to retire it yet.

## Known limits

- **Self-removal with no admin online.** A device may revoke itself, but only
  an Admin rotates. Until one is online, the latest epoch still wraps a revoked
  device and every member holds its writes (`EpochBook::can_seal`); they go out
  once the new epoch (or a re-grant) lifts the hold.
- **Legacy trust-log migration (browser upgrade).** The pre-v2
  `riftpipe:trust` key held the log of whichever board was open last. It
  migrates into this browser's hosted board only if its founder is this
  device — but that founder check can't tell a board this device hosted from a
  *joined* board it first claimed, so the latter's log (and the old shared
  OPFS tree adopted alongside) can land on the hosted board, which then looks
  claimed by this device. A foreign-founded log is dropped (gossip restores the
  real one) and the old tree goes to `.legacy-root/` instead.
