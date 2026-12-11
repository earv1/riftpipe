//! Deterministic builders for detached Verified integration tests.

use crate::identity::{DeviceId, DeviceKey};
use crate::seal::{
    check_range, sign_range, CheckedSeal, ControlId, EditPayload, GenerationRef, GrantId, SealBody,
    SealContext, SealError, TrustPrefixLookup,
};

pub use crate::verified::{
    images::ImagesFixtureBuilder, registers::RegistersFixtureBuilder, text::TextFixtureBuilder,
    wal::WalFixtureBuilder,
};

const TOPIC: [u8; 32] = [1; 32];
const ACTIVATION: [u8; 32] = [2; 32];
const TRUST_HEAD: ControlId = ControlId([3; 32]);
const GRANT: GrantId = GrantId([4; 32]);

struct FixturePrefix(DeviceId);

impl TrustPrefixLookup for FixturePrefix {
    fn check_grant(
        &self,
        head: ControlId,
        grant: GrantId,
        author: DeviceId,
    ) -> Result<(), SealError> {
        if head != TRUST_HEAD {
            return Err(SealError::Need);
        }
        if grant != GRANT || author != self.0 {
            return Err(SealError::WrongContext);
        }
        Ok(())
    }
}

pub struct SealFixtureBuilder {
    key: DeviceKey,
    prefix: FixturePrefix,
}

impl Default for SealFixtureBuilder {
    fn default() -> Self {
        let key = DeviceKey::from_seed(&[7; 32]);
        let prefix = FixturePrefix(key.id());
        Self { key, prefix }
    }
}

impl SealFixtureBuilder {
    pub fn draft(
        &self,
        path: impl Into<String>,
        generation: GenerationRef,
        count: u16,
        payload: EditPayload,
    ) -> SealBody {
        SealBody {
            topic: TOPIC,
            activation: ACTIVATION,
            author: self.key.id(),
            trust_head: TRUST_HEAD,
            grant: GRANT,
            nonce: [0; 16],
            path: path.into(),
            generation,
            parents: Vec::new(),
            count,
            payload,
        }
    }

    pub fn sign(&self, draft: SealBody) -> Result<Vec<u8>, SealError> {
        sign_range(&self.key, draft)
    }

    pub fn check(&self, bytes: &[u8]) -> Result<CheckedSeal, SealError> {
        check_range(bytes, &SealContext::new(TOPIC, ACTIVATION, &self.prefix))
    }

    pub fn build(&self, draft: SealBody) -> Result<CheckedSeal, SealError> {
        self.check(&self.sign(draft)?)
    }
}
