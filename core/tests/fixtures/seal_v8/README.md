# v8 seal wire pins

`envelopes.txt` records one line per `EditPayload` variant in wire order:
`variant seal-id-hex signed-postcard-envelope-hex`. The drafts are in
`core/src/seal/tests.rs`; all use the Ed25519 seed `[7; 32]`. The text draft
covers both text steps and a baseline reference, the image draft covers both
image operations, and the lifetime and data drafts cover the other generation
encodings. Repeated-byte IDs are opaque test references, not derived baseline IDs.

`alternate-signature.txt` is a valid second Ed25519 signature over the same text
seal ID. It uses the same secret scalar and public key but a different signing
nonce (`SHA-512([42; 32] || signature_message)` reduced mod the group order).
It pins the distinction between a verified envelope and the body-derived seal ID.

Check the pins with `cargo test -p riftpipe-core seal` on hal. Any intentional
wire change needs an explicit format review; do not regenerate pins to clear a
failing test.
