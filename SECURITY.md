# Security & trust model

This document describes **who can read and write a shared riftpipe board**, what
is enforced cryptographically, and what is not yet. It is deliberately honest
about the boundary: a board is **sealed to link-holders** — outsiders, the relay,
and the nodes storing its DHT record are locked out — but among link-holders
there is not yet any authorship or read/write distinction.

Diagrams here are generated from [`likec4/security.likec4`](likec4/security.likec4)
via `npm run diagrams` — edit the model, not the images.

## TL;DR

- **The share link is a bearer capability.** It grants full read and write
  access on an unclaimed board. On a claimed board, the Admin chooses what
  the link alone grants; membership is per device.
- **But only link-holders can find or read a board.** The gossip topic is
  `H(secret)` and every message is AEAD-sealed with a key derived from the same
  secret — so a stranger who only learns the host's public key (or a node storing
  the DHT record) cannot derive the topic, and the relay carries only ciphertext. (Shipped as
  `PROTOCOL_VERSION` 2; the secret rides the link fragment.)
- **Among holders there is not yet any authenticity.** One shared symmetric key
  means any *holder* can still forge messages attributed to other peers, freeze a
  file, or replace a document — sealing stops outsiders, not insiders. Closing
  that needs **signing** (below), which isn't built yet.
- **Restricted (claimed) boards seal content under a rotating epoch key.** Each
  approved device gets the key wrapped to its own encryption key; removing a
  device rotates to a new epoch wrapped only to those remaining. The removed
  device cannot decrypt new Restricted content sealed under that epoch
  (`PROTOCOL_VERSION` 4); it still has any access the link grants in Viewer or
  Editor mode. **Open boards are unchanged:** an unclaimed board is still
  Editor-by-link — the link is full
  read + write access, and removing one person there still means minting a new
  board (new secret ⇒ new link) and re-sharing with everyone else.
- **A claimed board has a general-access dial** (`PROTOCOL_VERSION` 7):
  Restricted (the default), Anyone-with-link **Viewer** (link-holders read, only
  members write) or Anyone-with-link **Editor**. It is one Admin-signed
  `TrustEntry::Access`, set from the kanban's Share → General access, with
  `connect --accept --access <mode>`, or live with `riftpipe access <dir> <mode>`.
- **Fresh boards are creator-bound** (`PROTOCOL_VERSION` 8): a new board mints a
  `t2.` ticket (`BoardSecret::CreatorBound`) whose `v2` KDFs bind the creator's
  `DeviceId` into the topic and keys. Only the creator's `BoundGenesis` — or a
  targeted `ClaimDelegation` (`d1.` token / `delegate-claim`) — can claim it.
- **Optional on-demand board server** (`PROTOCOL_VERSION` 9, `docs/server.md`): a
  scale-to-zero sync relay enrolled as a normal, revocable `Role::Member`
  (`TrustEntry::Server`). Peers check a 161-byte epoch-keyed head object before
  waking it, and stored bundles are AEAD-encrypted at rest (`RPB1`).

If a board is sensitive, treat the URL like a password. In Editor mode,
anyone you share it with can read and write the board.

## Today: sealed to link-holders

![Sealed board — today](docs/diagrams/sealed_today.png)

### What a share link grants

The share link's URL fragment (`#…`) carries a **ticket**: for legacy v1 boards
without extensions, a 32-byte random **secret** plus the host's relay/direct
address (`hex(secret || postcard(EndpointAddr))`, identical on browser and
CLI); for creator-bound boards or tickets carrying TLV extensions,
`t2.<base64url>` (unpadded base64url of postcard-encoded `TicketV2 { board, host,
exts }`, where `board` is `BoardSecret::CreatorBound { nonce, creator }` and
TLV tag `1` is reserved for `ServerHint`). The fragment never leaves the browser — it isn't
sent to the Pages server, and doesn't appear in referrers or server logs (the one
property that makes a URL an acceptable place to put a secret at all).

Possession of that link is **full read + write**. There is no invite step, no
approval, no viewer/editor distinction — yet.

**Logs never carry it.** A peer's output is a log (a pod log, a launchd/systemd
journal, loki), so `connect --accept`, `share`, `connect <link>` and `boards run`
name a board by its **fingerprint** (the first 8 hex of the topic, below) and the
host's public EndpointId, never by the ticket. The ticket goes to the owner-only
`<dir>.ticket` sidecar (sealed for a board `riftpipe boards` manages); it is printed
only on request: `riftpipe boards link <slug>`, or `--print-ticket` on `share` /
`connect --accept` (the npm wrapper passes it, since it hands the ticket to its caller).

**Nor should argv.** Any user on a machine sees every process's arguments (`ps`), and
the shell keeps them in its history. `riftpipe boards join -` reads the link from stdin
(`--link-file <file>` from a file); `boards run` then starts the board in-process, so
the link never reaches an argument list. `boards join '<link>'` still works but warns,
and `riftpipe connect '<link>' <dir>` / `join <ticket> <file>` take it only as an
argument: `ps` shows it for as long as they run.

**Card links carry the fingerprint, not the secret.** A card's shared link (the web app's
Copy link, `riftboard link`) is `?b=<slug>&fp=<fingerprint>&card=<id>`: it names the board by
the sender's slug and by the same fingerprint the logs use, so the receiving device opens the
unique board with that fingerprint even if the sender's slug is not valid in the browser. The
fingerprint is 32 of the topic's 256 bits: it doesn't let anyone find, join or read the board,
but two card links with the same fingerprint may refer to the same board. A link whose fingerprint
matches none of a device's boards never opens a card, even when a board there has the link's slug;
the device says the link's board isn't there. If the 32-bit fingerprint matches multiple boards,
the app doesn't guess by slug or list
order. It names the local candidates and asks the user to choose from the board list. Only a
link without `fp` falls back to the slug; an empty, malformed or repeated `fp` is rejected.

### The rendezvous id is derived from the secret

A board is an [iroh-gossip](https://github.com/n0-computer/iroh-gossip) topic, and
the `TopicId` is **`blake3::derive_key("…topic…", secret)`** — a one-way function
of the secret (for `BoardSecret::CreatorBound { nonce, creator }`, derived via a
domain-separated `v2` context over `blake3::derive_key("riftpipe creator secret v1",
nonce || creator)`). A stranger who learns the host's public `EndpointId` (which
n0's discovery infrastructure sees) *cannot* derive the topic, so they can't find
the board. This is Hypercore's `discoveryKey = hash(publicKey)` idea, applied to
our gossip topic. The DHT record (`--discovery dht|both`, below) follows the same
rule: it lives under a key derived from the secret (with separate `v2` rendezvous
key and AEAD contexts on creator-bound boards), never under an EndpointId,
and its content is sealed — so it doesn't widen the attack surface either.

### Every frame is sealed

Each gossip frame is AEAD-sealed with **XChaCha20-Poly1305** under a *separate*
key, `blake3::derive_key("…aead…", secret)` (domain-separated from the topic id,
so neither reveals the other). Creator-bound boards use distinct `v2` BLAKE3
contexts across topic, mesh AEAD, rendezvous key/AEAD, wake, and head keys — so
a `v2` board cannot be downgraded to `v1`, and `BoardSecret` never exposes raw
secret bytes to callers. XChaCha's 192-bit nonce lets every peer use a fresh
random nonce with no shared counter — essential in a mesh where everyone encrypts
independently. The relay and any non-holder see only ciphertext and cannot inject
a frame that will decrypt. A peer on the wrong secret lands on a different topic
and never even becomes a neighbor (verified: a one-byte-corrupted ticket never
syncs). Sealing wraps each frame *after* chunking, so it composes with the 4 KiB
chunk framing (a 12 KiB file syncs sealed + chunked, browser↔CLI).

The lot lives in [`core/src/security/crypto.rs`](core/src/security/crypto.rs) so native
(`sync::mesh`) and browser (`web::gossip`) derive the identical topic + key and
interoperate.

### What is NOT yet enforced — the insider gap

![Remaining: signing](docs/diagrams/remaining.png)

Sealing stops *outsiders*. It does nothing about a misbehaving *holder*, because
every holder shares the one symmetric key. Gossip's `delivered_from` is the
relaying peer, not the author, and frames are sealed but **not signed**, so any
link-holder can still:

- **Forge `Presence`/`Version`** for other peers (the routing map and the
  version-mismatch banner trust the claimed id).
- **Freeze a structural file** by broadcasting an `Lww` with `version = u64::MAX`
  (LWW versions are unvalidated wall-clock ms — nothing newer ever wins).
- **Replace a whole text document** by crafting one with a higher origin agent id,
  which the origin-conflict adoption rule in `core::sync` accepts.
- **Delete any file** on an open board (`SyncMsg::Delete`, protocol v6), just as
  it can overwrite it: a delete that carries the holder's current content
  fingerprint (or its whole text frontier) is applied. A concurrent edit the
  deleter hadn't seen still wins, but nothing checks who deleted.

Closing this is the **signing** follow-on: a per-message Ed25519 signature makes
authorship provable (killing the forgeries), and a read/write key split — a
signing key distinct from the read/seal key — enables genuine **view-only links**.
Both are natural once messages are signed; neither is built yet.

### What the transport already protected

Independently of the above, the iroh/QUIC transport encrypts each hop, so the n0
relay only ever saw ciphertext in transit; the app-layer sealing additionally
blinds the relay to the *topic* and makes the content unreadable even to a peer
that reaches the swarm on a guessed address. The relay still sees **connection
metadata** (which endpoints talk, when).

### Discovery metadata (`--discovery`)

How peers find each other is a separate metadata question from what they say.
`connect --discovery n0|dht|both` (browser: `setDiscovery`, kanban `?discovery=`)
picks it; `n0` is the default.

| Party | `n0` (default) | `dht` | `both` |
|---|---|---|---|
| **n0 DNS** (`dns.iroh.link`) | every endpoint's id, relay URL and IP (it publishes), plus every lookup by id | **nothing** | as `n0` |
| **n0 relays** | which ids connect, and when | same | same |
| **pkarr relay operator** (default `pkarr.pubky.app`, `relay.pkarr.org`, or `--pkarr-relay`) | nothing | a blinded key, a fixed-size 600-byte ciphertext, when it changes, and the client IPs that read/write it | as `dht` |
| **BitTorrent-DHT nodes** — only with `--direct-dht` (native, opt-in) | nothing | as the relay operator, plus our UDP address on the DHT | as `dht` |
| **Link holders** (incl. revoked devices) | — | can read the record and overwrite or blank it | as `dht` |

- **The record key is blinded.** It is `derive_key("riftpipe board rendezvous key
  v1", secret)`: someone who knows a host's EndpointId can't work out where its
  board's record lives, and nothing is published under any EndpointId. The
  content (≤ 6 members' ids, one relay URL and ≤ 3 IP addresses each) is
  XChaCha20-Poly1305-sealed under a separate key derived from the same secret.
- **The record's size is constant.** The plaintext is zero-padded before sealing,
  so every record is exactly 600 bytes of ciphertext whatever the member count or
  address mix.
- **IP-level co-membership is visible** to a relay operator or DHT node that sees
  several clients touch the same key — the key is opaque, but the requests are not.
- **The direct BitTorrent DHT is opt-in** (`connect --direct-dht`, native only;
  pkarr relays are the default backend). When on, the CLI binds a random UDP
  port on all interfaces, resolves and contacts the crate's public bootstrap
  hosts (`router.bittorrent.com`, `dht.transmissionbt.com`, `dht.libtorrent.org`,
  `relay.pkarr.org`) and then arbitrary DHT nodes, and runs **client-only**: a
  deny-all request filter means it never answers, routes or stores anything for
  other DHT users, even if the library's adaptive mode promotes it to server
  mode. The nodes it queries see our IP and the blinded key.
- **The signing key is shared by every link holder**, including a device that was
  revoked from a restricted board (the record follows the board secret, and
  revocation doesn't rotate it). Such a holder can read the member list and can
  overwrite or blank the record. That is a **rendezvous denial of service only**:
  the ticket's host address and gossip's own address exchange still work, and the
  record never carries content or keys.
- **Packet sequence numbers outrun skewed clocks.** A publish is signed with
  `max(now, newest stored packet + 1)`, so one member whose clock runs fast
  can't lock the others out of the record; entries stamped more than 60 s in
  the future or older than 30 min are dropped when resolving.
- **Discovery settings are per peer, not per link.** A CLI joining a browser's
  `?discovery=dht` share link ignores those query parameters and uses its own
  `--discovery` (default `n0`) — pass `--discovery dht` to keep n0 DNS out.
- **n0's relays and DNS can be replaced** (`RIFTPIPE_IROH_RELAY` / `RIFTPIPE_IROH_PKARR`; browser
  `setIrohNet`). With both set, n0 sees nothing. The replacement relay sees what n0's relays would (which ids
  connect, and when), and the pkarr relay sees each endpoint's id and relay URL, as n0's DNS would. A relay set
  without a pkarr relay turns EndpointId lookup off, rather than falling back to n0's DNS.
- **`?pkarr=` on a link can be rewritten** by whoever forwards the link. The record
  stays sealed (the relay can't read or forge members), but the substituted relay
  learns the IPs of the members that use it and when they're online — the same
  metadata a default relay sees. Share links over a channel you trust, or set
  `VITE_PKARR_RELAYS` at build time.

## Restricted boards: epoch-sealed content

A **restricted** CLI board (`connect … --restricted`) or a **claimed** browser
board means true **Restricted** access, not "view open, write gated": content
is sealed a *second* time, inside the outer board-secret frame, under the
current **epoch key** (`core::epoch`, `PROTOCOL_VERSION` 4). The topic and the
outer seal stay exactly as described above — a rotated topic would split the
swarm and strand late joiners — so content, not the rendezvous, is what
rotates.

- **Two-layer seal.** `MeshMsg::Sealed` carries `Sync`/`SignedSync` sealed
  under `MeshCipher::from_epoch(key)`, bound to `(seq, id)` as AEAD associated
  data so a header can't be swapped onto another body. A not-yet-approved
  device still exchanges `Request`/`Trust`/`Epoch` control messages under the
  outer seal only — it just can't open `Sealed` content.
- **Wrapped keys travel Admin-signed.** `MeshMsg::Epoch(EpochAnnounce)` carries
  one wrapped copy of the epoch key per authorized device, signed by an Admin;
  peers accept an announce only from a signer their trust log already knows is
  an Admin. An 8-byte key fingerprint (not the key) identifies "which epoch,"
  so two Admins rotating at the same instant converge on the same winner
  everywhere.
- **Any online Admin rotates on revoke, and auto add-wraps on grant.** An
  Admin rotates whenever the epoch it holds still wraps a device the trust log
  has just revoked (`riftpipe revoke <dir> <id>`, or the browser owner's
  "Remove"); any online Admin also wraps a newly-granted device into the
  current epoch without a rotation, which is what makes `--grant`/"Approve"
  deliver read access, not just write access.
- **Joining.** A restricted joiner (CLI `connect … --restricted [--name]`,
  browser "Ask to edit") broadcasts a self-signed request — device id,
  encryption key, name — under the outer seal. Admins see it with a safety
  code (a hash of those three fields) to compare out-of-band before approving
  (`riftpipe approve <dir> <safety-code>` or the browser's "Approve"). On the
  CLI, `.riftpipe-auth.json` is a machine-local dotfile (never synced) holding
  device ids, names, roles and safety codes only, never keys.
  - *The safety code is only 32 bits*, so a link-holder can grind a request
    (a fresh key, or a name variation) whose code matches someone else's in
    minutes. Two defenses keep that from picking the wrong device on the CLI:
    a native peer accepts a request only if its signed name is already
    canonical (at most 256 bytes, trimmed, no control or Unicode format
    characters such as bidi overrides or zero-width spaces), so what an Admin
    sees is exactly what was hashed; and when two listed requests share a
    code, `riftpipe approve <dir> <code>` refuses and asks for the device id.
  - *The list is capped at 64 requests per session*, so a link-holder can fill
    it with junk — a known insider-DoS limit. A request dropped by a full list
    is invisible, so a listed one could have been ground to share its code:
    a full list also refuses re-signed (renamed) entries, and once anything
    was dropped the state file reports `inboxOverflow` and `approve` refuses
    safety codes for the rest of the session — confirm the device id
    out-of-band and approve by id (`riftpipe grant <dir> <id>` also works).
  - The browser inbox does not apply the name rule or the cap yet; it lists
    every request, so a colliding code shows up as a second row with the same
    code.
- **Older epochs keep working for the session.** Keys are kept as long as the
  process runs, so content sealed under any epoch you hold still opens; a
  message for an epoch you don't hold yet is parked (bounded) and replayed
  once its key arrives.
- **What a revoked device sees.** It stays a gossip member — it still opens
  `Presence`/`Version`/the trust log (including its own `Revoke`)/`Request`s/
  `Epoch` announces, so it learns device ids and how many devices are wrapped
  in, but not the new epoch key. On a Restricted board, content sealed under
  the new epoch fails to open (native logs `[epoch] no key for epoch N — this
  device is not wrapped in`; the browser reports `canRead: false`). Peers that
  have seen the revoke reject its writes in Restricted and Viewer modes. With
  the link it still reads in Viewer mode, or reads and writes in Editor mode.
  A **text** edit it made after the revoke but that reached a member before
  the member saw the revoke is accepted there and re-sent under the member's
  signature. Each text op still names its author
  device: the CRDT agent is `d<device tag>.<session>`. The Admin device that
  signed the revoke took a snapshot of the revoked device's ops it already
  held. When a later op from that device reaches it, it normally undoes it
  with an ordinary edit (late insertions deleted, late deletions restored),
  and that edit then reaches everyone; the caveats under "Late edits from a
  revoked device" below list where it falls short. "Later" means later than
  the revoker's own view, not later than the revoke: an edit the revoked
  device made *before* the revoke, but that the revoker hadn't received yet,
  is undone too. Until the revoker next syncs, late edits stay visible on the
  peers that took them in. Not covered yet: LWW files,
  `row.toml` records, `.wal` logs, images and file deletes, which a member can
  still re-send without the author. It keeps whatever it already decrypted. During the
  propagation window, a remaining member that hasn't yet seen the revoke
  still seals under the old epoch, which the revoked device can still read —
  inherent to eventual consistency, not a bug. A member that has seen the
  revoke but not yet the new epoch holds its writes (it never seals under an
  epoch that still wraps a revoked device) and sends them once the new epoch
  arrives.
- **Deletes are content.** A tree/mesh `Delete` (and its `Restore`) travels
  inside `SignedSync`/`Sealed` exactly like a write. On a Restricted board it
  is signed, sealed under the epoch and trust-gated: an authorized device's
  delete lands, a removed (or never-granted) device's delete is rejected
  everywhere, and its
  removal stays local to that device (`e2e/delete-claimed.mjs`,
  `run-restricted-mesh.sh`).

### Late edits from a revoked device (provenance, phase 1)

- **Stops:** an honest-but-revoked device, meaning a removed member or a lost
  device that keeps editing offline through the normal app.
- **Does not stop:** a malicious holder of the revoked key. Agent names aren't
  signed per op, so during the propagation window it can label ops with
  another device's agent name, and those survive. A revoked device running a
  build older than this change uses random agent names and isn't covered.
- **Who compensates:** only the device that signed the revoke. Natively, the
  board writer holds `.riftpipe-sync/<hex topic>/late.lock` and stores the
  snapshot in `recovery.bin` in the same directory. In the browser the snapshot
  lives in IndexedDB (`riftpipe-recovery-v2`, `boards` store, keyed by topic).
  One tab holds a board's compensator Web Lock to plan new undos. Any current
  tab can finish a saved undo under the separate, short-lived operation lock.
  Re-granting the device drops the snapshot; it does not cancel a saved undo.
- **If that device is gone for good:** another Admin re-revokes from a CLI
  device, `riftpipe revoke <dir> <device id>`. That device takes over from its
  own current view: late edits it already holds stay. Don't re-revoke while
  the original revoker is still in use, because both would then restore late
  deletions (duplicated text).
- **Sync before you revoke.** The snapshot is the revoking device's view at
  the moment of the revoke. Every op of the revoked device it doesn't hold yet
  counts as late — including edits made well before the revoke that every
  other member already has. Revoking from a device (or tab) that was offline
  for a week undoes everything the revoked device wrote that week, on every
  member. Open the board and let it sync first. The kanban member list warns
  while the browser isn't connected to any peer; being connected doesn't
  prove a sync round has finished, and the snapshot isn't delayed until one
  has (that needs the revoke to wait on anti-entropy state it doesn't see).
- **Crash and storage recovery.** The revoking device first stores the signed
  removal and its text snapshot as one recoverable intent. If it cannot store
  that intent, it does not send the removal. For an undo, it stores the exact
  CRDT operations and the version of the file that was visible before the
  write. It verifies that the new record contains those operations before
  replacing the file or publishing the undo. A restart or browser tab takeover
  resumes the same intent, rather than inventing edits from matching file
  bytes. While a known card is blocked, its uncommitted state is left out of
  sync; an unreadable recovery store pauses managed text recovery for the
  board. A saved edit is based on the last version that was visible, not on an
  unseen merge. If storage cannot establish that version, recovery waits
  rather than overwriting the file; a browser save can report an error instead
  of claiming it was saved. Browser tabs serialize recovery changes. This does
  not protect against deleted or rolled-back local storage or an external
  native writer racing the final file replacement.
- **Native recovery scope.** Recovery guarantees cover the board's canonical
  paths and its own staging files; content the local user duplicates under
  another name (`cp`, hard link, rename) is local authorship, as on main.
- **Pair mode.** The recovery protocol above is for the board mesh, not
  WebRTC pair sync. Pair writes to shared browser storage are fenced against
  mesh recovery; a failed inbound pair projection can still need another
  sync, as before.

#### Caveats (phase 1)

- **A concurrent honest delete can be undone.** If an honest member and the
  revoked device delete the same characters concurrently, the revoker treats
  whichever delete comes first in its own history as the real one. When that
  is the revoked device's, the text comes back although the honest member
  deleted it too; the member has to delete it again.
- **A re-grant by another Admin can arrive too late.** The revoker drops its
  snapshot only when its own trust log shows the device authorized again. If
  another Admin re-grants the device while the revoker is offline, and the
  device's new writes reach the revoker (relayed by a member) before the
  `Grant` entry does, those writes are undone everywhere, and dropping the
  snapshot afterwards doesn't bring them back.
- **The signing tab records its own view.** Another tab on this device can
  finish a saved undo; only the tab holding the compensator lock plans new
  ones. Until that tab sees the affected text, the late changes may remain
  visible.
- **Equal characters.** The compensating edit is built from the characters
  themselves (not a text diff), so of two equal adjacent characters it removes
  the late one.
- **Publication check and tabs on an older build.** Before a browser tab
  advertises or serves a card, it checks that the card's cached record is
  still the canonical one. To keep that cheap, a tab trusts the records it last
  read or wrote while the board's record token, kept in the same IndexedDB
  store, is unchanged. Every record write or removal sets a fresh token before
  and after itself, under the recovery lock. A tab on a build from before the
  token writes records without setting it. While such a tab is open on the
  same board after a deploy, a newer tab can go on publishing a record that
  the older tab has just replaced, for example an undo superseding late edits.
  That lasts until the older tab's sibling wake reaches it, or for at most the
  30 s recheck interval. Reloading every tab of the board after a deploy
  closes the window.

## General access (protocol v7)

A claimed board's **general-access dial** decides what the link alone grants. It
is one Admin-signed trust-log entry, `TrustEntry::Access { mode, clock, by,
nonce, sig }`, and both drivers derive their mode from it through one function,
`core::epoch::board_mode`: an unclaimed board is **Editor**; a claimed one follows
the winning `Access` entry, defaulting to **Restricted** — so a board claimed
before v7 keeps exactly its old behaviour.

| Mode | Link-holder reads | Link-holder writes | Members |
|---|---|---|---|
| **Restricted** (default) | no — content sealed under the epoch key | no | read + write |
| **Anyone with the link — Viewer** | yes | no | read + write |
| **Anyone with the link — Editor** | yes | yes | read + write |

- **One winner everywhere.** An `Access` entry applies only while its signer is
  an Admin (one from a not-yet-known signer waits in the buffer, like a grant —
  capped, and neither persisted nor re-sent until it applies). The winner is the
  largest `(clock, by, nonce)` among entries whose signer is an Admin *right
  now*, so two Admins moving the dial at once converge on the same setting, and
  revoking an Admin drops its settings whatever order the revoke and its entries
  arrive in. A new entry's clock is one past the winner's; `u64::MAX` is
  rejected, so no entry can be out of reach.
- **Viewer = unsealed content + signed writes.** Content travels as plain
  `SignedSync` inside the outer frame seal — whose key comes from the link
  secret, so every link-holder can read it; no extra key, no content-wire
  change. Writes apply only if signed by a trust-log member
  (`AccessMode::admit`, one write-gate table for both drivers).
- **Readers' requests are answered untrusted.** A non-member's
  `Hello`/`ScopedHello`/`Resync` or image `StratAdvert` is answered through
  `Syncer::receive_untrusted_read`: what it claims to hold never advances our
  view of it and nothing it sends is applied — without this a link-holder could
  never catch up.
- **View-only devices send nothing.** A non-member on a Viewer board sends only
  read requests. Its CLI edits stay on its machine (with a one-time `[access] …
  view-only for this device` warning); the browser board and card drawer are
  read-only, with an "Ask to edit" button. It always gives way on a text-doc
  origin conflict, so a doc it seeded locally can't win. **Approving it — or
  switching the board to Editor — publishes whatever it held**, under its own
  signature, like a keyless Restricted joiner's held edits (the CLI's approve
  hint says so).
- **A mode change re-sends.** Every peer that isn't view-only logs `[access]
  board access is now …` and broadcasts its whole state in the new mode's
  format, so newly admitted readers catch up at once.
- **A member that missed the switch is repaired.** The `Access` entry goes out
  once; a member that loses that frame would keep writing in the old format —
  unsealed after a switch to Restricted, i.e. readable by link-holders. A peer
  that sees an authorized member's content in the other format (unsealed while
  it is Restricted — it drops it — or sealed while it isn't) re-sends its
  winning `Access` entry swarm-wide, at most once per member per 30 s
  (`AccessResend`), so the leak lasts one write, not until the next reconnect.
- **`--access` sets only a fresh setting.** `connect --accept --access <mode>`
  moves the dial only on a board with no stored setting; after a live change
  (`riftpipe access <dir> <mode>`) a restart keeps the stored one and warns, so
  a restart can't reopen a board that was cut off.
- **Entering Restricted rotates.** The Admin that switches a board from Viewer
  or Editor to Restricted also rotates the epoch key, so content sealed after
  the switch uses a key minted after it — link-holders never held an epoch key,
  and the rotation gives a clean break.
- **Housekeeping runs in every claimed mode.** Epoch rotation on revoke,
  wrapping newly granted devices, and members asking to be wrapped run on any
  claimed board, so a device revoked while the board is Viewer is rotated out
  at once and a later switch back to Restricted is instant. Sealed content
  still opens in every mode (for any epoch we hold), so writes sealed before a
  switch still land.
- **A revoked member on a Viewer board becomes a link-holder.** Its writes are
  dropped, but it still reads (it holds the link) until the board goes
  Restricted, whose rotation blinds it.
- **v6 peers stay Restricted.** A v6 peer can't decode `Trust(Access)` and skips
  it, so it keeps treating a claimed board as Restricted: it seals its writes
  and drops unsealed ones. Sync with it degrades, confidentiality doesn't; the
  version-mismatch banner surfaces it.

Tests: `core::epoch` (`admit_truth_table`, `board_mode_follows_genesis_and_setting`),
`core::identity` (`access_*`), `tests/mesh.rs` (`viewer_mesh_*`,
`access_dial_transitions_gain_then_lose_link_read`), `e2e/run-access-dial-native.sh`,
`e2e/access-dial.mjs`.

## Expiring invite links

riftboard's share actions (Share → Copy invite link, a card's Copy link) hand out **invite links**, not the
board's ticket (`core::invite`, `web/src/security/invite.rs`; design:
[`docs/planned/invite-links.md`](docs/planned/invite-links.md)). The `#…` fragment, which browsers don't send to
servers, carries `inv1.<key>.<board id>.<expires_ms>`: a random 128-bit invite key, the board's one-way id
(`blake3::derive_key("riftpipe board id v1", topic)`, 128 bits), and the expiry.

- **Records on the board.** Each invite is a record in the board's tree (`invites/<id>.rec`), signed by its maker
  over the key, board id, expiry and creation time. A revocation is signed into the same record. A claimed board
  honors a record only if its maker may write there, and a revocation only if it comes from the maker or an
  Admin. Anyone who can read the board can read its live invite keys. They let you ask, not join.
- **A link works only once it's activated.** Opening Share makes a fresh invite key in the page's memory and
  shows its link; nothing is recorded. Copying it (the button, Ctrl/Cmd+C or any copy of the link field) records
  it first and copies only once the record is stored, so a failed write copies nothing — except where the page
  has no async clipboard API: there the browser's own copy fires first, with the record written alongside it, so
  a write that fails there warns and says not to send the link already copied. Copying the same draft again,
  once it's active, hands back the same key rather than minting a new one. A card's Copy link makes and records
  one in a single step. Every new draft is a new key: revoking one ends only that link. A link that was never
  activated has no listener, so whoever opens it waits until it expires.
- **Labels.** A record may carry what the link opens (an app-defined target, such as a card id), a title and its
  maker's device name, signed by the maker. Owner devices only show it; it grants nothing. A record without a
  valid label is still honored. Devices from riftpipe 0.1.11 and older skip the label and drop it if they
  rewrite the record.
- **Pruning.** An owner device that may answer invites deletes records a day past their expiry, revoked or not.
- **A private channel per invite.** The channel's gossip topic, frame key and pkarr record derive from the
  invite key, so only link holders find it. Owner devices with the board open listen on every invite that
  hasn't expired. The channel carries requests and answers, never board content.
- **Requests** are the signed `JoinRequest` Ask to edit sends, in an envelope the same device key signs over
  `(invite id, nonce, sent_ms)`. An owner device ignores one that is more than 10 minutes old (replay), takes at
  most 10 new requests a minute, holds at most 20 (one row per device), and drops one that isn't re-sent for
  10 minutes.
- **Safety code.** Both screens show `JoinRequest::safety_code()`, which hashes the requester's signing key,
  encryption key and name. A substituted request shows a different code. The owner approves only if the codes
  match.
- **Only the owner's click lets anyone in.** Only an Admin (any device, on an unclaimed board) sees and answers
  requests. Approve grants the requester and sends the board link, sealed to the encryption key the code covers
  and bound to `(invite id, device, nonce)`. The requester opens it only for its own pending request, and only
  if the link's board has the invite's board id. An impostor answering in the owner's place can't make it open
  another board.
- **Expiry and revocation.** After 24 hours, or once revoked, owner devices answer requests with "expired" or
  "revoked" and show nothing. The requester also reads the expiry from its link. Requests waiting on an invite
  that ends are dropped.
- **Accepted limits.**
  - Anyone holding a live link can ask, see that an owner device is online, and write the channel's pkarr
    record (a denial of service).
  - The requester can't authenticate a deny, revoked or expired answer, because it holds no trust log. A forged
    one only means asking for a new link.
  - A device's clock decides when its own copy of an invite expires.
  - A device whose clock runs more than a day fast deletes live invite records, for every device.
  - Each deleted record leaves a tombstone in the tree; tombstones aren't collected yet.

**Old links stay valid.** Links that carry the board's ticket (`#<secret + address>`, made before invites) keep
working until the board secret changes, so no existing member breaks. **There is no path that rotates a board's
secret**:

- On a Restricted board, the epoch rotation on revoke rotates the content key, not the secret (see *Restricted
  boards* above). An old link there gets you only "Ask to edit".
- On a Viewer board, an old link reads the board. On an open or Editor board, it reads and writes.
- Retiring old links on those boards means switching the board to Restricted, or moving to a new board (a new
  secret).

## Passkey device linking (protocol v5)

On a claimed browser board the owner can register a **passkey** ("🔑 Claim with
passkey" / "🔑 Add passkey"); another of the owner's devices that has the same
passkey (synced by iCloud Keychain / Google Password Manager / 1Password, a
security key, or a phone) then joins with **"🔑 Link with my passkey"** — no
approve click. Two trust-log entries carry it (`core::identity`,
`PROTOCOL_VERSION` 5); the WebAuthn ceremony is `web/src/security/passkey.rs`, the
check `core::passkey`.

- **Registration is Admin-signed.** `TrustEntry::Passkey { cred, role, by, … }`
  is signed by `by`'s Ed25519 device key and applies only while `by` is an
  Admin. It stores public data only (credential id, COSE alg, public key, RP
  ID). There's no proof-of-possession assertion at registration — an Admin can
  already grant anyone, so a bogus registration only hurts its own board.
- **Every link is verified offline on every peer**, native and browser.
  `TrustEntry::PasskeyLink { device, cred_id, nonce, assertion }` applies only
  if the assertion checks out against the registered key: ES256 or EdDSA
  signature over `authenticatorData ‖ SHA-256(clientDataJSON)`,
  `rpIdHash == SHA-256(rp_id)`, the user-present flag set,
  `type == "webauthn.get"`, and the challenge equal to
  `blake3("riftpipe-passkey-link-v1", board, founder, device, nonce)` (`board` =
  the gossip topic `H(secret)`) — so an assertion is scoped to **one board and
  one device** and can't be replayed onto another board that registered the
  same passkey (even one founded by the same browser), or for another device.
  A link is de-duplicated by `(device, cred_id, nonce)`, not its signature
  bytes — ES256 signatures are malleable (`(r, n−s)` verifies too), so a
  signature-keyed id would let a removed device re-apply its own old link.
- **A linked device is an Admin** (the role stored in the registration; the UI
  always registers Admin — the passkey is the owner's identity). A passkey
  speaks only while its registrant is still an Admin.
- **Reading starts once an online Admin wraps it in.** The linked device
  broadcasts its `PasskeyLink` then its read request; any online Admin holding
  the epoch key wraps it into the current epoch, same as after an approve.
- **v4 peers don't understand it.** A v4 peer fails to decode the new `Trust`
  frames and skips them, so it never authorizes a passkey-linked device and
  drops its writes; the version bump surfaces the mismatch.

Known limits:

- **No attestation**: any authenticator is accepted (ES256 or EdDSA only —
  e.g. Windows Hello's RS256 keys can't be registered).
- **No passkey revocation yet.** A compromised passkey keeps linking devices
  for as long as its registrant is an Admin — mint a new board.
- **Revoking a passkey-linked device doesn't stick against the passkey
  holder**, who can simply link again. By design: the passkey *is* the owner.
- **The sign counter is ignored** (synced passkeys report 0), so a cloned
  authenticator isn't detected.
- **User verification isn't required.** The ceremony asks for it as
  `"preferred"` and the check requires only user *presence*, so a security key
  with no PIN or biometric links a device with just a touch — whoever holds
  that key can add an Admin device.
- **RP ID = the page hostname.** Every project page on `<user>.github.io`
  shares the passkey (a page there could request an assertion from it), and a
  board claimed on one host can't be passkey-linked from another.
- **IP-address origins are unsupported** (WebAuthn rejects them); the passkey
  buttons are hidden there — use `localhost`, not `127.0.0.1`.
- **A still-open v4 tab** rewriting `riftpipe:trust:v2:<topic>` can drop the
  v5 entries from localStorage; gossip restores them from peers.

## Creator-bound claims (protocol v8)

Fresh boards (`t2.` tickets, `BoardSecret::CreatorBound { nonce, creator }`) bind
the creating device's `DeviceId` into the board secret and `v2` KDFs:

- **Board-scoped `BoundGenesis`:** On a creator-bound board, legacy
  `TrustEntry::Genesis` is rejected and `TrustLog` accepts only
  `TrustEntry::BoundGenesis { founder, delegation, sig }`, whose signed payload
  includes the board's gossip topic (`riftpipe-bound-genesis-v1`) so a genesis
  from one board cannot be replayed onto another.
- **Unclaimed boards stay `LinkEditor`:** Until a valid `BoundGenesis` is
  applied, an unclaimed creator-bound board remains open (`AccessMode::LinkEditor`)
  so link-holders can collaborate before the creator claims it.
- **Targeted `ClaimDelegation`:** The creator can delegate the right to claim an
  unclaimed board to one specific target `DeviceId` via `ClaimDelegation {
  delegate, nonce, sig }` (carried in `MeshMsg::ClaimDelegation` or an offline
  pasteable `d1.<base64url>` token via `riftpipe delegate-claim` /
  `acceptClaimDelegation`). `BoundGenesis` and `ClaimDelegation` carry no
  wall-clock expiry; `riftpipe claim --force` or `delegate-claim --force`
  replaces or cancels an unused pending delegation on the host.
- **Host persistence (`.riftpipe-host.v2`):** Native creator-bound hosts store
  `HostFile` (version 2, postcard-encoded) in `<dir>/.riftpipe-host.v2`,
  including `sk`, `board`, `auth_mark`, and any pending `delegated`
  `ClaimDelegation`.
- **Lost-creator recovery:** If the creator's `.device` key is lost before the
  board is claimed (and no valid `ClaimDelegation` was issued), the board cannot
  be claimed in place — copy the files to a fresh board.

## On-demand board server (`PROTOCOL_VERSION` 9)

An optional scale-to-zero board server (`riftpipe server`, `docs/server.md`)
keeps boards catch-up-ready when all peers are offline without introducing a
new privileged role:

- **Revocable `Role::Member`:** Enrolling a server adds a normal device key
  (`TrustEntry::Server`) with `Role::Member` (never Admin). Removing the server
  revokes its device and rotates the Restricted epoch so it cannot decrypt
  subsequent Restricted content.
- **`RPB1` at-rest encryption:** Persisted board bundles (`bundles/<topic>.rpb`)
  and metadata (`meta/<topic>.rpm`) are AEAD-encrypted (XChaCha20-Poly1305) under
  `SERVER_STORAGE_KEY` with object-name-bound AAD (`RPB1 || object_name`). Each
  bundle carries a monotonic `bundle_gen` inside the encrypted `BoardBundleV1`
  payload, checked against `meta/<topic>.rpm`'s `min_bundle_gen`; loading an
  older bundle fails closed (`BundleError::Rollback`).
- **Two-layer epoch-keyed 161-byte head object:** `GET /heads/<head_id>` serves
  a fixed-size 161-byte object (`Cache-Control: no-store`, `CORS: *`) so peers
  can detect whether they are already converged without waking the pod.
  - The outer layer (`HeadOuter`) is sealed under the board-secret-derived
    `head_key` and exposes `auth_digest` and `epoch_id` to link-holders.
  - On Restricted boards, the inner `state_box` (`updated_ms`, `state_digest`)
    is sealed under the active epoch key; a revoked member can still open
    `HeadOuter` to learn the board moved on, but `open_head_state` returns
    `None` so `updated_ms` and `state_digest` remain confidential.
  - *Residual metadata risk:* anyone who knows `head_id` and polls the public
    head URL can observe HTTP `ETag` or ciphertext byte changes (indicating
    that a write or rotation occurred), even without being able to decrypt the
    inner state.
- **SSRF defenses:** Clients validate server URLs with `validate_server_url`
  (HTTPS required unless `ALLOW_DEV_URLS=1`; loopback, private, link-local,
  and metadata IP ranges rejected) and enforce a DNS-rebinding guard at connect
  time. On `POST /wake`, the server strips all `ip_addrs` from caller-supplied
  `peer_addr` hints and accepts only relay URLs matching `ALLOWED_RELAYS`.
- **Pre-seed link refusal & `AuthComplete` holdback:** Until an enrolled board
  has completed its initial seed sync from an authoritative Admin
  (`seed_device_id`), the server refuses `"link"`-scoped wakes with `401` and
  holds back `AuthComplete` so peers never treat an unseeded server as
  authoritative for trust state.
- **Request inbox cap & `InboxOverflow` propagation:** Pending join requests
  stored for an offline Admin are capped at `REQUEST_INBOX_CAP` (64). Exceeding
  the cap persists `inbox_overflow = true` in the encrypted bundle
  (`bundles/<topic>.rpb` / `BoardBundleV1`) and delivers a signed
  `MeshMsg::InboxOverflow` to the returning Admin, setting
  `inboxOverflow: true` in `auth_state_json()` so safety-code approval warns
  that requests were dropped.
- **Max-1-pod cost bound & wake throttling:** Deployments cap scale-out at one
  replica (`maxReplicas: 1` in KEDA HTTP). Per-board wake cooldowns (including
  a stricter private-board link-holder throttle, default 1 per 5 min) and
  `no_peer` cooldown timestamps are persisted in metadata and enforced with
  `429 Retry-After` before flushing `200 OK` or loading bundles, even across
  scale-to-zero restarts.
- **Whole-bucket storage-rollback trust boundary:** Checking `bundle_gen`
  against `meta.min_bundle_gen` detects single-object bundle rollback, but an
  attacker with write access to the backing object store who rolls back both
  `bundles/<topic>.rpb` and `meta/<topic>.rpm` together (whole-bucket
  rollback) cannot be caught by the stateless server alone. Preventing
  whole-bucket rollback requires storage-layer controls (IAM append-only
  policies or S3 Object Lock) outside Rust.

## Still open

- **Signing (insider authenticity) + read/write split** — described above; the
  next security step.
- **Passkey revocation** (an Admin-signed entry retiring a registered passkey),
  the QR / short-code device-link variant, and a CLI passkey ceremony (native
  peers verify passkey entries but can't create or assert passkeys).

### Known limits

- **A viewer's lying `Hello` costs replies.** A link-holder on a Viewer board
  can send `Hello`s claiming any state; they never change what we believe it
  holds, but each draws replies and can trigger extra anti-entropy rounds.
  Insiders could already do this.
- **A current Admin can exhaust the dial's clock.** An Admin that signs an entry
  at `u64::MAX - 1` leaves no higher clock for anyone; only revoking it frees the
  dial (its entries stop counting). Admins are trusted with the dial anyway.
- **Before the trust log arrives, a fresh link-holder applies anything.** Until
  it learns the board is claimed, a new device treats it as open (Editor): a
  write another link-holder forges in that window lands on its screen, and a
  forged LWW file with a huge version stays there. If that device is approved
  later, its held state republishes the forgery under its own signature.
  Members never accept it (they gate on the trust log they already hold).
- **A device that joined by a link claims only once it has caught up.** In the
  browser, `lockBoard()` and Claim with passkey reject ("Board still syncing…")
  on a board this device joined by a link until the session has caught up with
  a peer that holds the board's full auth log: the link's host, or any other
  member that says so with `AuthComplete` (below). Such a peer's auth log
  arrives ahead of its Hello. A board already known to be claimed just returns
  `false`. While no such peer is online a joined device can't claim, and each
  new session (a reload) waits again. The host's own session never waits.
- **Why catching up with another member is safe.** Each device keeps the first
  claim it hears (next item), so a joiner may claim only once it holds every
  claim the peer it caught up with holds, and that peer must hold every claim
  that reached the board's host. A member that reports "unclaimed" therefore
  counts only after a full auth-log exchange with a peer that holds it all:
  - A peer sends `AuthComplete` (its id, and the founder its trust log names,
    if any) only when its session hosts the board (a browser that made the
    board or opened its own link; the CLI on `share`, never on `join`), or has
    itself caught up this way. It sends it after its whole trust log and epoch
    announces and ahead of its Hello: on each new neighbor, and once more, log
    first, when it catches up.
  - A joiner counts a peer's Hellos only after an `AuthComplete` straight from
    that peer, and only if it names no founder or the founder the joiner
    already holds. A peer that knows a claim the joiner hasn't applied yet
    counts once the joiner has applied it.
  - So "caught up" passes only along a chain of such peers back to a session
    that hosts the board. A joiner that never reached one never vouches for
    anyone.
  - A peer that predates `AuthComplete` skips it and never sends it, so it
    counts only as the link's host, as before.
  - A joiner forgets a peer's `AuthComplete` when that peer stops being its
    neighbor; on reconnect the peer's next catch-up sends a fresh one. A kept
    entry could still say "unclaimed" after the peer learned a claim while away.
  - It forgets every peer's `AuthComplete` when it loses received messages
    (gossip reports `Lagged`, or a batch can't take the storage lock): a newer
    one naming a claim, the claim itself, or the peer's disconnect, may be
    among them. A Hello received before the loss no longer counts either, even
    one still being applied or waiting to confirm. Until a peer sends a fresh
    `AuthComplete`, its Hellos don't count. The link's host counts as a peer
    that predates `AuthComplete` (above) only until the first loss, or until it
    sends one; after that only by its latest one.
  - While its claim waits after such a loss, the joiner asks its neighbors
    for a fresh one (`AuthCompleteRequest`, every 10 s until it catches up). A
    peer that would send `AuthComplete` on a new neighbor answers a request
    straight from a neighbor the same way: auth log, `AuthComplete`, Hello; at
    most once per neighbor per 5 s. A peer that predates the request skips it,
    so a joiner whose only neighbor is such a peer waits until its neighbors
    change or it reloads.
  - `AuthComplete` isn't signed, so a link-holder can lie with it. A lying
    link-holder (an "unclaimed" `AuthComplete` and a Hello) can end an honest
    joiner's wait while the owner's claim hasn't reached it, so the joiner may
    claim the board itself and fork onto its own claim. That is comparable to
    what a link-holder can already do: send its own claim first and fork the
    joiner onto that (next items). Either way the owner's board and the devices
    holding its claim are unaffected.
- **An owner's claim can still race a joiner's (legacy v1 boards only).** On
  legacy v1 boards (`BoardSecret::Legacy`), the member a joiner caught up
  with vouches only for the auth log it holds, which has every claim made
  before the member last synced with a peer that held them. A claim made after
  that, and not yet arrived at the joiner, isn't covered: the joiner sees an
  unclaimed board and may claim. That includes a claim made before the member
  sent `AuthComplete`, while the member was cut off from the owner (it caught
  up while the board was open, then lost touch and still says "unclaimed").
  Catching up with the link's host has the same kind of window: a claim the
  host hadn't heard when it sent its Hello. If the owner's claim arrives first,
  the joiner adopts it (the first claim it hears) and `lockBoard()` returns
  `false`, so the window closes once the claim has spread. If the joiner claims first, it keeps its own claim
  and ignores the owner's when it arrives. Every device still settles on exactly
  one genesis, the first it applies, and keeps it across reloads, so the state
  converges and never flips back and forth. It converges as two forks, though,
  as the next item describes. Which claim should win such a race is the open
  owner decision on tk_b5b0eccc.
- **A competing claim splits the devices that hear it first (legacy v1 boards
  only).** On legacy v1 boards (`BoardSecret::Legacy`), a board has one
  genesis, and each device keeps the first one it applies (`TrustLog`); a later
  genesis from another founder is ignored. A link-holder that claims a board
  before hearing the owner's claim (in the window above, or a modified client
  that skips the wait) forks itself off. A device that
  hears its claim before the owner's follows that fork for good: the owner's
  grants, epochs and content never land there, and a reload keeps it (web test
  `a_stray_claim_heard_first_splits_a_third_device`). The owner's board and the
  devices that hold its claim are unaffected, so it is a fork, not a takeover.
  There is no tie-break rule yet.
- **Creator-bound claim limits:**
  - *Unclaimed `LinkEditor` window:* while a creator-bound board is unclaimed,
    any link-holder can still read and write under `AccessMode::LinkEditor`
    until `BoundGenesis` lands.
  - *Leaked creator `.device`:* anyone who steals the creator's `.device` key
    before claim can sign `BoundGenesis` or a `ClaimDelegation`.
  - *`--force` double-delegation:* `delegate-claim --force` (or `claim --force`)
    replaces or cancels an unused local delegation, but because `ClaimDelegation`
    is clockless, a previously issued `d1.` token remains cryptographically valid
    until some `BoundGenesis` is applied first.
  - *`.riftpipe-host.v2` backup rollback:* restoring an older `.riftpipe-host.v2`
    together with an older `auth.state` can roll back `auth_mark` or pending
    delegation state, just like `.riftpipe-host`.
  - *Lost creator before claim:* if the creator's `.device` is lost before
    claiming (and no `ClaimDelegation` was saved), the board stays permanently
    unclaimed; copy the files to a new board.
- **The npm wrapper has no `--access`.** Use the `riftpipe` binary directly.
- **A self-removal with no admin online holds every member's writes.** A
  device may revoke itself, but only an Admin rotates the epoch. Until an
  Admin comes online and rotates, the latest epoch still wraps a revoked
  device, so remaining members hold their writes (never sealing under an epoch
  the leaver can read) and send them once the new epoch arrives.
- **Browser upgrade from the shared-tree layout.** The old single
  `riftpipe:trust` log migrates into this browser's own hosted board only if
  this device founded it. That log was written by whichever board was open
  last, so a log this device founded on a *joined* board it first claimed
  lands on the hosted board (which then looks claimed by this device), along
  with the old shared OPFS tree adopted there. A tree that can't be adopted
  safely is kept in `.legacy-root/` (never synced). See
  `docs/security/architecture.md`.

## Untrusted image input

A peer's `.png` (a board attachment, a folder file under `algo = "image"`) and
every tile in an image patch are decoded on receipt by the pure-Rust `png`
crate (no C decoder, no `unsafe` codec code of ours). Decoding is bounded: a
whole image at most 16384 px a side and 16,777,216 px in total (a patch's size
register outside that is dropped) under a 96 MiB decoder memory limit, APNG
rejected; each tile entry is refused from its header unless it is exactly
64×64 (coordinates below 256), under a 1 MiB decoder limit, so a tile claiming
a huge size costs no allocation. Versions above 2^62 are rejected and an entry
raises the image clock only once it validates, so a hostile stamp can't
overflow the clock (a member can still pin an image's clock at 2^62, after
which same-tile conflicts are decided by hash order alone — see DESIGN §17.4). A malformed or oversized file is simply not
synced (never a panic). An insider can still make peers spend CPU inflating
and decoding up to one 64×64 tile per entry (a patch is bounded by the
transport's message limit) — the same exposure as any large write.

### Card markdown

The kanban card view renders `card.md` and comments as markdown
(markdown-it, `html: false`), then sanitises the output through a strict
DOMPurify allowlist (no `src`/`srcset`/`style`, `ALLOWED_URI_REGEXP` for
`http(s):`/`mailto:` only), so neither raw HTML nor a crafted link can
execute. An image resolves **only** to `attachments/<name>` (or
`./attachments/<name>`) in *this card's own* attachments, `<name>`
percent-decoded, sanitised and `.png/.jpg/.jpeg/.gif/.webp` (no SVG, which can
carry script); the bytes come from the board's own OPFS and are shown
through a revocable `blob:` URL, capped at 16 MiB. Any other image source —
`http(s):`, `data:`, absolute, `..`, another card — shows only as its alt
text or (`http(s):`) a plain, never-fetched link. `index.html`'s CSP
(`img-src 'self' blob: data:; object-src 'none'; base-uri 'self'`) backstops
all of this: even a renderer bug can't fetch a remote image.

## Local state

Live reconnection keeps a little state next to a board so a restart resumes the
same board. None of it ever syncs (dot-paths are machine-local):

- **`<dir>/.riftpipe-host.v2` and `<dir>/.riftpipe-host`** (CLI `connect --accept`)
  hold the host's iroh secret key **and the board secret**. Fresh creator-bound
  boards write postcard-encoded `HostFile` (version 2, including `sk`,
  `BoardSecret::CreatorBound`, `auth_mark`, and any pending `ClaimDelegation`)
  to `.riftpipe-host.v2`; legacy boards use text `.riftpipe-host`. `read_host`
  fails closed (`Err(InvalidData)`) on any existing unparseable or corrupt host
  file rather than minting a new board over it. The board secret is
  ticket-equivalent: anyone who
  reads this file can join, read and (on an open board) write the board. Guard it
  like `<dir>/.device`; it is written mode `0600`. `--new-board` deletes it and
  mints a new board/link. A `--restricted` host resumes only together with the
  board's persisted trust log + epochs (next bullet) founded by this `.device`.
  Otherwise (a dir hosted by an older build or hosted open, or a missing,
  rejected or rolled-back state file) it refuses with a hint to use
  `--new-board`. On resume a `--grant` for a device the log already knows is
  skipped, so a device revoked live stays revoked; re-authorize it live with
  `riftpipe grant`. A restricted host also keeps a high-water mark on line 3:
  the item count of its last `auth.state` save (next bullet).
  `riftpipe boards host <slug> --access <mode>` mints the host file and, in the
  same step, saves the founder's trust state a first host start would (this
  `.device` as founder, the access setting, epoch 1, the mark), so the first
  `boards run` resumes it like any restart. It founds only a host file it just
  minted, never one already in the dir: an existing board without a trust log
  stays refused.
- **`<dir>/.riftpipe-endpoint`** (CLI joiner: `connect <link> <dir>`, `boards join`)
  holds the joiner's iroh secret key, so every session on that dir dials out as
  the same EndpointId, as a browser keeps `riftpipe:iroh_sk`. It is not a board
  secret and grants no access to the board (the link does; on a restricted board
  the `.device` key does), but whoever reads it can impersonate this device's
  endpoint address to peers. It is handled like `.device`: mode `0600`, sealed in
  a sealed dir (`boards`-managed), and a sealed copy that won't open is an error,
  never minted over (that session joins with a one-off id). Deleting it just
  gives the next session a new id.
- **`<dir>/.riftpipe-sync/<hex topic>/auth.state`** (restricted CLI host or joiner):
  - It holds the trust log and the epoch announces this peer accepted, **never
    a raw epoch key**. Wraps are ciphertext to each recipient, and this device
    re-opens its own with its `.device` seed, the same as the browser's
    `riftpipe:epochs:<topic>`.
  - It is mode `0600`, updated by read-union-write, with a synced temporary
    file, atomic rename, and checked parent-directory sync before publication.
    A local revoke and its cut are stored together in `recovery.bin` **before**
    `auth.state` is changed. If the auth save fails after that, recovery retries
    the same signed revoke before resuming trust and sync effects. A restricted
    host saves its genesis and `--grant`s before going online, so an interrupted
    first run can still be resumed.
  - Rollback: the item count only grows, and a restricted host records it in
    `.riftpipe-host` after each save. On resume a state with fewer items than
    that mark (an older copy of `auth.state`, e.g. restored to undo a live
    revoke) is refused. Residual risk: someone who can write the dir can roll
    back `.riftpipe-host` together with it (or restore a whole-dir backup);
    this check doesn't stop that, and a joiner has no mark at all. A rolled-back
    joiner trusts the old log until the board's catch-up reaches it.
  - Restoring a backup on purpose: `riftpipe boards reset-auth-mark <slug>`
    drops the mark from a listed host's `.riftpipe-host` (unsealed, rewritten
    without line 3, sealed again and read back before it replaces the file) and
    prints the count it removed. It refuses while the board's peer is running
    (a fresh `.riftpipe-auth.json`), since a running host records the mark
    again on its next save. Anyone who can run it as this user could already
    edit the files, so it adds no new rollback path. Redo any revoke made after
    the restored copy was saved.
  - A keyed-BLAKE3 tag (key from the `.device` seed) and the board id guard
    it. A corrupt, edited or foreign file is rejected whole: a restricted
    host refuses to resume; a joiner ignores it and relearns from the board.
  - The tag doesn't stop someone who can read `.device`; guard the dir.
  - Not wire-visible; `PROTOCOL_VERSION` is unchanged.
- **Recovery stores** are local, not synced. Native `recovery.bin` and the
  browser's `riftpipe-recovery-v2` IndexedDB store contain signed removal
  intents, cuts and exact text histories for pending projections, not raw
  epoch keys. In the browser, IndexedDB holds the authoritative accepted trust
  log; localStorage is a notification mirror and can supply the existing trust
  log on first use. Recovery protects completed storage operations across a
  restart, not disk failure, profile eviction or a rolled-back backup. The
  unreleased phase-1 recovery format is not migrated. Close older tabs before
  opening the board with a new build; older tabs don't honor the recovery locks.
- **`<dir>/.riftpipe-peers`** and the browser's `riftpipe:peers:<topic>`
  localStorage key hold a per-board list of recently seen peer EndpointIds —
  public ids, no secrets. The native file also keeps each id's last-seen
  time (unix seconds, so it shows roughly when each peer was last around) and,
  for a direct neighbor, its last-known address: one relay URL and up to 3 IP
  addresses with ports (so a restarted host re-dials its joiners without n0
  DNS). Those IPs say where each peer connected from, so the file is written
  mode `0600` (tmp file + rename); like every dot-path it never syncs. Ids
  unseen for `RIFTPIPE_PEER_MAX_AGE_DAYS` (default 7) are dropped, their
  addresses with them. The browser's copy holds ids only.
- **`.riftpipe-sync/`** (natively `<dir>/.riftpipe-sync/<hex topic>/`, in OPFS per board) holds each
  path's CRDT history / LWW version in plaintext, next to the plaintext files it
  materializes — no more sensitive than the tree itself (though history can retain
  text since deleted from a file). A **deleted** text file's history is kept too,
  in its tombstone record (natively in the same `.riftpipe-sync/<hex topic>/`
  dir, next to `auth.state`), in plaintext like live records — deleting a file
  does not remove its past contents from this device's sync state.

## How other local-first / P2P systems handle this

Researched 2026-07-19 from primary sources. The recurring patterns below are what
the shipped sealing model was built from.

| System | Share capability | Rendezvous vs read key | Read/write split | Revocation | Authenticity |
|---|---|---|---|---|---|
| **riftpipe (today)** | Link = 32-byte secret + host address | **`topic = H(secret)`** — blinded; frames AEAD-sealed with `KDF(secret)` | None yet (link = full access) | Restricted boards: rotate + re-wrap to remaining; open boards: new link | Sealed but **unsigned** (any holder can forge) |
| **[iroh-docs](https://docs.rs/iroh-docs/latest/iroh_docs/sync/enum.Capability.html)** | `DocTicket` = capability + peer addrs | NamespaceId (public key) is the read cap | **Yes**: `Read(NamespaceId)` vs `Write(NamespaceSecret)` | None documented | Namespace + author signatures |
| **[Hypercore](https://docs.pears.com/building-blocks/hypercore)** | 32-byte public key | **`discoveryKey = hash(publicKey)`** — swarm can't derive read key | Yes (single-writer: secret signs, public reads); Autobase adds `addWriter`/`removeWriter` | Writer removal via Autobase | Per-block signatures |
| **[Earthstar](https://earthstar-project.org/docs/how-it-works)** | Share **address** (read) + **secret** (write) | Address = discovery **and** read | **Yes** (address vs secret; `~@name` path ownership) | None — "make a new share and migrate" | Per-document signatures |
| **[Willow/Meadowcap](https://willowprotocol.org/specs/meadowcap/index.html)** | Unforgeable capability token bound to a pubkey | Peers must *prove* read cap during sync | **Yes** (distinct read/write cap types; delegation chains) | Expiry + owner overwrite | Capability-chain-verified signatures |
| **[Yjs / y-webrtc](https://github.com/yjs/y-webrtc)** | Room name (+ optional password) | Password encrypts signaling traffic — server can't read | None (password gates entry, not role) | New room/password | None (auth is the provider's job) |
| **[@localfirst/auth](https://github.com/local-first-web/auth)** | Seitan-style single-use **invitation** | Transport-agnostic; peers mutually authenticate against a signed team chain | Role-based (lockbox-distributed role keys) | **First-class**: remove member/device + key rotation & re-encryption | Hash-chained signed actions |
| **[Keyhive/Beelay](https://www.inkandswitch.com/keyhive/notebook/)** (Ink & Switch) | Doc = public key delegating to keys/groups | Sync servers get only ciphertext ("pull") | **Yes** (pull < read < write < admin) | **Coordination-free**, via BeeKEM (TreeKEM-style group rekey) | Ed25519-signed ops w/ audience + timestamp binding |
| **[Cabal](https://cabal.chat/)** | Single shared key (`cabal://…`) | Key = discovery + full access (like us) | None | Subjective moderation (per-user, after the fact) | — |
| **[SSB private groups](https://github.com/ssbc/private-group-spec)** | Shared symmetric group key | `group_id` is safe to publish; content is envelope-encrypted | None (one group key) | New **epoch** key on exclusion | — |

### The patterns worth stealing

1. **Blind the rendezvous layer** — derive the discovery/topic id from a one-way
   function of a secret the discovery infrastructure never sees (Hypercore's
   `hash(publicKey)`; y-webrtc's password-encrypted signaling; Keyhive's
   ciphertext-only sync servers). *Shipped* as `topic = H(secret)` + AEAD frames,
   and the same for the DHT record's key (see *Discovery metadata* above).
2. **Split read from write** — the write key is always a *signing* key, which buys
   authenticity for free. *Not yet:* riftpipe currently has one secret = full
   access, like Cabal and passwordless y-webrtc. This is the signing follow-on.
3. **Sign every operation** — a peer that can *receive* data still can't *inject
   accepted* data without a signing key. *Not yet* — this is what would close the
   forge/freeze/replace insider abuses listed above.
4. **Rotation is the revocation story** — no surveyed system revokes a bearer
   capability per-person; they all rekey an encrypted group and let past-replicated
   data stay readable. Our "new secret ⇒ new link" ("New board") is the same shape.

### The bearer-URL caveat, from the W3C

The [W3C TAG's *Good Practices for Capability URLs*](https://www.w3.org/TR/capability-urls/)
names the two structural limits we inherit by putting a secret in a link: it's
hard to tell a leaked capability from a legitimate one ("there is nothing to
distinguish legitimate access from illegitimate access"), and revocation is
all-or-nothing because the URL "tends to be designed to be the same for everyone."
Their mitigations — HTTPS, `rel="noreferrer"`, keeping secrets in the fragment
(which we do), and issuing *multiple* capability URLs so one can be revoked
without cutting everyone off — are the tools this and the read/write follow-on
lean on.

## Reporting

Please report security issues privately, through GitHub's private vulnerability reporting: the repository's
**Security** tab → **Report a vulnerability**
(<https://github.com/earv1/riftpipe/security/advisories/new>). Don't open a public issue for a vulnerability.

This is a personal research project, not a production service: there is no bounty and no response-time promise,
but every report is read. Nothing here has undergone a formal security audit; the threat model above is the honest
current state, not a guarantee.
