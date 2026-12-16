# Knock: request access from a board link

**Status:** built behind riftboard's board links (riftpipe card `tk_8ee4d876`). The threat model is in
[`SECURITY.md`](../../SECURITY.md) → *Knock*.

## What it does

It works like Google Docs. Anyone who opens a board link on a device that doesn't have the board can press
**Request access**. Every owner device that has the board open shows "*name* wants access", with the
request's safety code and Approve / Deny. The requester's page shows the same code. Approve sends the invite
back, sealed to the requester's device key, and the requester's page opens the board ("Approved by *device*").

Requests reach the owner only while an owner device has the board open. Nothing is stored on a server. If no
owner answers, the requester sees "Waiting for the owner to open the board…", and the page keeps asking
while it stays open. Both sides point to the invite link for when the owner isn't around.

## What a board link has

Name-only links (the address bar's `?b=<slug>`, card links) carry no secret. They carry the board's public
**knock id** `k=<32 hex>`: 128 bits of `derive_key("riftpipe knock id v1", topic)`. It isn't secret and
can't be turned back into the topic, so it doesn't let anyone find, join or read the board. The slug is a
per-device label and names nothing. Card links also keep the 32-bit `fp` the logs use. A link with no `k`
(made before this) can't request access; the page says to ask the owner for a fresh link.

## How (`core::knock`, `web/src/knock.rs`)

- **Knock channel.** `knock_secret = derive_key("riftpipe knock v1", knock id)`. The channel's gossip topic
  and frame key come from `knock_secret` exactly as a board's come from its secret. Because the knock id is
  public, so is the channel: it carries requests and answers only. An owner device with the board open joins
  the channel and publishes itself into a pkarr record keyed by `knock_secret` (`core::rendezvous`, in every
  discovery mode). A requester resolves that record and joins through the devices it lists.
- **Request.** The signed `JoinRequest` that "Ask to edit" already sends (device id, encryption key, name),
  in an envelope signed by the same device key over `(knock id, nonce, sent_ms)`. It's re-sent (re-signed,
  same nonce) at 5 s, 15 s, then every 60 s, and at once when a peer joins the channel.
- **Safety code.** Both screens show the request's `JoinRequest::safety_code()`, the #62 code, unchanged. It
  hashes the requester's signing key, encryption key and name, so a swapped request shows a different code
  on the owner's screen. The owner approves only if the codes match.
- **Owner devices.** A device listens while its board is open. It shows requests only if it could let
  someone in: an Admin on a claimed board, or any device on an unclaimed one.
- **Approve.**
  1. On a claimed board, the device grants the requester (Member) and takes in its join request, so the
     requester is wrapped into the epoch (what approving Ask to edit does).
  2. It seals the board's invite link to the encryption key the safety code covers (an X25519 sealed box,
     context `"riftpipe invite seal v1"`, with `(knock id, device, nonce)` as associated data).
  3. It broadcasts the answer, signed by the approving device and carrying its name.

  The requester opens the invite only if it is sealed to its own key for its own pending knock, and the
  invite's board hashes to the knock id it asked for. It then joins the board already granted.
- **Deny.** A signed deny for `(device, nonce)`; the requester shows "*device* declined".
- **Other owner devices** clear a request once they see an answer to it signed by an Admin (any device on an
  unclaimed board), and re-send that answer if the requester asks again.

## Safeguards (kept light)

- **No secret in any URL.** Links carry the knock id only. The invite travels sealed to one device key and
  is never put in the address bar.
- **The owner's click is the only way in,** after comparing the safety code. Nothing on the knock channel
  grants anything.
- **Impostor owner.** A forged invite must open to a board whose topic hashes to the 128-bit knock id, which
  can't be ground. A forged deny is unauthenticated for the requester (it has no trust log), and only means
  asking again.
- **Rate limit.** An owner device takes at most 10 new requests a minute and holds at most 20, one row per
  device. A request not re-sent for 10 minutes is dropped. A request whose `sent_ms` is more than 10 minutes
  off is ignored (replay).
- **Accepted limits.** Anyone with a link can request access, see that an owner device is online, and
  write the knock record (a denial of service).

## Alternatives considered

- A **mailbox on hal** would also hold requests while the owner is offline, but it puts a server and its
  metadata in the path. The owner chose not to have one.
- An **out-of-band code or QR** that the owner scans needs a human round trip each way.

Native peers (`riftpipe boards run`) don't listen yet. Requests show on owner devices running the browser app.
