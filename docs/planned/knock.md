# Knock: request access from a board link

**Status:** being built (riftpipe card `tk_8ee4d876`). This page is the design. Once it ships, the threat model
moves into [`SECURITY.md`](../../SECURITY.md).

## What it does

It works like Google Docs. Anyone who opens a board link on a device that doesn't have the board can press
**Request access**. Every owner device that has the board open shows "*name* wants access: Approve / Deny".
Approve sends the invite back, sealed to the requester's device key, and the requester's page opens the board.

Requests reach the owner only while an owner device has the board open. Nothing is stored on a server. If no
owner answers, the requester sees "Waiting for the owner to open the board…", and the page keeps asking
while it stays open. Both sides point to the invite link for when the owner isn't around.

## What a board link has

The address bar and card links (`?b=<slug>&fp=<fp>…`) carry no secret, only the board's 32-bit public
fingerprint (`fp`, the first 4 bytes of the gossip topic; see SECURITY.md → *Card links carry the
fingerprint*). The slug is a per-device label and names nothing, so a link needs `fp` to request access.
Owner devices write `fp` into the address bar for that reason.

## How

- **Knock channel.** `knock_secret = derive_key("riftpipe knock v1", fp)`. Its gossip topic and frame key
  come from `knock_secret` exactly as a board's come from its secret (`core::knock`). Because `fp` is public,
  this channel is public too: it carries requests and answers only, never board content. An owner device
  with the board open joins the channel and publishes itself into a pkarr record keyed by `knock_secret`
  (`core::rendezvous`, as for the board record). A requester resolves that record and joins the channel
  through the devices it lists.
- **Request.** A request is the signed `JoinRequest` that "Ask to edit" already sends (device id, encryption
  key, name, safety code), plus an envelope signed by the same device key over `(fp, nonce, sent_ms)`. It's
  re-sent at 5 s, 15 s, then every 60 s, and at once when a peer joins the channel.
- **Owner devices.** A device listens while its board is open. It shows requests only if it could let
  someone in: an Admin on a claimed board, or any device on an unclaimed one.
- **Approve.**
  1. On a claimed board, the device grants the requester (Member) and wraps it into the epoch, as approving
     Ask to edit does.
  2. It seals the board's invite link to the requester's X25519 key (the `core::keywrap` sealed box, context
     `"riftpipe invite seal v1"`, with `(fp, device, nonce)` as associated data) and broadcasts it on the
     knock channel.
  3. The requester opens the invite only if it is addressed to the nonce of its own pending request and the
     invite's board topic starts with `fp`.

  The requester then joins the board already granted.
- **Deny.** The owner device sends a deny for `(device, nonce)`, and the requester shows "The owner declined".

## Safeguards (kept light)

- **No secret in any URL.** Links carry `fp` only. The invite travels sealed to one device key and is never
  put in the address bar.
- **The owner's click is the only way in.** Nothing on the knock channel grants anything. Only an Approve
  produces a grant and an invite.
- **Rate limit.** An owner device takes at most 10 new requests a minute and holds at most 20. Each device
  has one row, and a request it doesn't re-send for 10 minutes is dropped. A request whose `sent_ms` is more
  than 10 minutes off is ignored.
- **Accepted limits.**
  - `fp` is public and only 32 bits, so anyone who has a link can request access, see that an owner device is
    online, or write the knock record (a denial of service).
  - Boards whose `fp` collide share a channel. An invite is still checked against `fp`, and against the
    pending request.
  - A deny isn't authenticated. A forged deny only makes the requester ask again.

## Alternatives considered

- A **mailbox on hal** would also hold requests while the owner is offline, but it puts a server and its
  metadata in the path. The owner chose not to have one.
- An **out-of-band code or QR** that the owner scans needs a human round trip each way.
- A **longer public knock key** in links would close the 32-bit limits above, but it makes every link longer.

Native peers (`riftpipe boards run`) don't listen yet. Requests show on owner devices running the browser app.
