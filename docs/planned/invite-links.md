# Expiring invite links

**Status:** built (riftpipe card `tk_8ee4d876`). The threat model is in
[`SECURITY.md`](../../SECURITY.md) → *Expiring invite links*.

## What it does

Every way of sharing a board from riftboard gives an **invite link**: the Share dialog's *Copy invite link* and
each card's *Copy link*. An invite works for 24 hours, and the owner approves each use. The link holds a random
invite key, never the board's secret. Someone who opens it sees a safety code and waits. Every owner device that
has the board open shows "*name* wants access", with the same code and Approve / Deny. Approve sends the board
to the requester's device, sealed to its key, and the requester's page opens the board (or the card the link
named) with "Approved by *device*".

- **Waiting:** "Waiting for the owner… the owner needs to have the board open to approve you." Nothing is stored
  on a server; the page keeps asking while it's open. After two minutes with no owner device on the link's
  channel it adds that the link may not be active (it was never copied), and to ask for a new one.
- **Expired** (after 24 h): "This invite has expired — ask the owner for a new one". **Revoked:** "This invite
  was revoked — ask the owner for a new one".
- **Share dialog:** "Each time you open Share you get a new link. It starts working when you copy it, works for 24
  hours, and needs your approval when used." It lists the active invites (board or card title, who made it,
  time left), each with Revoke.
- **A member** who opens an invite link (they already have the board) goes straight to the board or card. No
  request is made.
- **The address bar** stays name-only (`?b=<slug>`). The name-only page still says to ask the owner for an
  invite link, and has the paste box.

## Link and record

The fragment (never sent to a server) is `#inv1.<key>.<board id>.<expires_ms>`. A card link adds `card=<id>` to
the query: `?b=<slug>&card=<id>#inv1.…`.

- **key:** 128 random bits. The invite's id, and the **channel secret** whose gossip topic, frame key and pkarr
  record are derived as a board's are from its secret, come from the key (`blake3::derive_key`).
- **board id:** 128 bits of `derive_key("riftpipe board id v1", topic)`, one-way from the topic. A device
  matches it against the boards it has. The requester accepts only an approval that opens to this board.
- **expires_ms:** the requester shows "expired" by itself, with no owner online. Owners enforce the signed copy
  in the record.

The board records each invite in its tree as `invites/<id>.rec`, signed by the device that made it, so every
owner device knows it. A revocation is signed into the same record. Only a device that can write the board can
make one, and a claimed board honors a record only if its maker may write there. Only the maker or an Admin can
revoke. Every link is a new invite: opening Share makes a fresh key that is recorded only when the link is
copied (the button, Ctrl/Cmd+C, or any copy of the link field), and a card's Copy link makes and records one
at once. Revoking one ends only that link. A record may carry a signed label (what it opens, a title, its
maker's name), which owner devices show in the list. Records are deleted a day after they expire.

## Protocol (`core::invite`, `web/src/security/invite.rs`)

1. While the board is open, an owner device reads `invites/` (every 5 s, and right after a local change) and
   joins the channel of every invite that hasn't expired. It lists itself in the channel's pkarr record. Once an
   hour it deletes records a day past their expiry.
2. The requester joins the channel and sends the signed `JoinRequest` that Ask to edit uses, inside an envelope
   signed over `(invite id, nonce, sent_ms)`. It re-sends at 5 s, 15 s, then every 60 s, and right away when a
   peer joins.
3. Both screens show `JoinRequest::safety_code()`, the #62 code, unchanged. It covers the requester's signing
   key, encryption key and name.
4. An Admin (any device, on an unclaimed board) approves:
   1. It grants the requester Member and takes in its join request, as approving Ask to edit does.
   2. It seals the board link (secret + its address) to the encryption key the code covers, with
      `(invite id, device, nonce)` as associated data.
   3. It broadcasts the answer, signed and naming itself.

   Deny, Revoked and Expired answers are signed the same way. Other owner devices clear a request once they see
   an Admin's answer to it.
5. Revoked invites stay listened to until they expire, so a request on one gets "revoked". An expired invite is
   left, and the requester's own clock already says it expired.

## Safeguards

- No secret in any URL. The invite key is in the fragment, and so never goes to a server.
- The owner's click is the only way in, after comparing codes. Holding the link only lets you ask.
- An impostor who holds the link can't make the requester open another board, because the board id is
  checked. It can forge a deny, revoked or expired answer, which only means asking for a new link.
- Rate limit: at most 10 new requests a minute and 20 held, one row per device. A request is dropped after
  10 minutes without a re-send, and a request whose `sent_ms` is more than 10 minutes off is ignored.

## Old links

Links that carry the board's ticket (`#<secret+address>`) keep working, so no existing member breaks. New links
use the invite format. See SECURITY.md for how long the old ones stay valid.

## Alternatives considered

- A public **knock** channel derived from the board's fingerprint would let anyone with a name-only link ask.
  It was dropped for links private to whoever holds them.
- A **mailbox on hal** would hold requests while the owner is offline. It would put a server and its metadata
  in the path.
- An **out-of-band code or QR** for the owner to scan needs a human round trip each way.

Native peers (`riftpipe boards run`) don't listen on invites yet. Requests show up on owner devices running the
browser app.
