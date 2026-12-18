//! Invites, the passkey ceremony, and secrets sealed at rest.

pub mod invite;
/// The browser WebAuthn ceremony for passkey device-linking (passkeySupported/claimWithPasskey/linkWithPasskey).
pub mod passkey;
/// The device key, iroh key and board secret, sealed at rest (unlockSecrets/secretGet/secretSet/secretRemove).
pub(crate) mod secrets;
