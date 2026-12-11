//! Canonical original-author envelopes. Checking an envelope does not install
//! it: projection still needs the typed objects and checked causal closure.

use std::{cell::Cell, fmt, marker::PhantomData};

use serde::{de, Deserialize, Deserializer, Serialize};

use crate::{identity, image, record, sync, wal};
use identity::{DeviceId, DeviceKey};

const BODY_DOMAIN: &str = "riftpipe-edit-range-v8";
const SIGNATURE_DOMAIN: &str = "riftpipe-edit-signature-v8";
const OBJECT_DOMAIN: &str = "riftpipe-object-v8";
pub const MAX_RANGE_BYTES: usize = 48 * 1024;
pub const MAX_RANGE_OPS: usize = 256;
pub const MAX_RANGE_PARENTS: usize = 256;
pub const MAX_PATH_BYTES: usize = 1024;
pub const MAX_OBJECT_BYTES: u32 = 48 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SealId(pub [u8; 32]);

impl SealId {
    /// Shared text agent and WAL writer: `s8-` plus lowercase unpadded Base32.
    pub fn agent(&self) -> String {
        let mut agent = String::from("s8-");
        data_encoding::BASE32_NOPAD.encode_append(&self.0, &mut agent);
        agent.make_ascii_lowercase();
        agent
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GrantId(pub [u8; 32]);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ControlId(pub [u8; 32]);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OpId(pub SealId, pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CharId(pub SealId, pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GenerationRef {
    Baseline,
    New,
    Existing(SealId),
}

/// Field order and all nested enum variant orders are wire format.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealBody {
    pub topic: [u8; 32],
    pub activation: [u8; 32],
    pub author: DeviceId,
    pub trust_head: ControlId,
    pub grant: GrantId,
    pub nonce: [u8; 16],
    pub path: String,
    pub generation: GenerationRef,
    #[serde(deserialize_with = "bounded_vec::<_, _, MAX_RANGE_PARENTS>")]
    pub parents: Vec<SealId>,
    pub count: u16,
    pub payload: EditPayload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditPayload {
    Create,
    Text(#[serde(deserialize_with = "bounded_vec::<_, _, MAX_RANGE_OPS>")] Vec<TextStep>),
    File(BlobRef),
    Fields(#[serde(deserialize_with = "bounded_vec::<_, _, MAX_RANGE_OPS>")] Vec<FieldOp>),
    Image(#[serde(deserialize_with = "bounded_vec::<_, _, MAX_RANGE_OPS>")] Vec<ImageOp>),
    Wal(#[serde(deserialize_with = "bounded_vec::<_, _, MAX_RANGE_OPS>")] Vec<WalOp>),
    Delete,
    Restore(#[serde(deserialize_with = "wire_vec")] Vec<SealId>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TextStep {
    Insert {
        raw_pos: u32,
        first_scalar: u32,
        text: String,
    },
    Delete {
        #[serde(deserialize_with = "wire_vec")]
        targets: Vec<CharSpan>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CharSpan {
    pub source: SealId,
    pub first_scalar: u32,
    pub len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectRef {
    pub hash: [u8; 32],
    pub len: u32,
}

/// Variant order is part of the object hash preimage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ObjectKind {
    BlobPiece,
    Png,
}

/// Hash the canonical postcard tuple `(domain, kind, bytes)`. The kind is
/// supplied by the payload slot; an object with identical bytes has a
/// distinct reference in each kind. This does not validate PNG contents.
pub fn object_ref(kind: ObjectKind, bytes: &[u8]) -> Result<ObjectRef, SealError> {
    let len = u32::try_from(bytes.len()).map_err(|_| SealError::Malformed)?;
    if !valid_object_length(len) {
        return Err(SealError::Malformed);
    }
    let encoded =
        postcard::to_allocvec(&(OBJECT_DOMAIN, kind, bytes)).map_err(|_| SealError::Malformed)?;
    Ok(ObjectRef {
        hash: *blake3::hash(&encoded).as_bytes(),
        len,
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRef {
    pub len: u64,
    #[serde(deserialize_with = "wire_vec")]
    pub pieces: Vec<ObjectRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldOp {
    pub key: String,
    pub value: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageOp {
    Dims { width: u32, height: u32 },
    Tile { x: u16, y: u16, png: ObjectRef },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalOp {
    #[serde(deserialize_with = "bounded_vec::<_, _, { wal::WAL_MAX_DEPS }>")]
    pub deps: Vec<OpId>,
    #[serde(deserialize_with = "bounded_vec::<_, _, { wal::WAL_MAX_PAYLOAD }>")]
    pub payload: Vec<u8>,
}

/// An authorized canonical envelope, not yet validated against path history.
/// Only [`check_range`] can issue one; deserializing a `SealBody` yields a draft.
///
/// ```compile_fail,E0277
/// use riftpipe_core::seal::CheckedSeal;
/// let _: CheckedSeal = postcard::from_bytes(&[]).unwrap();
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedSeal {
    id: SealId,
    body: SealBody,
    canonical: Vec<u8>,
}

impl CheckedSeal {
    pub fn id(&self) -> SealId {
        self.id
    }

    pub fn body(&self) -> &SealBody {
        &self.body
    }

    pub fn canonical(&self) -> &[u8] {
        &self.canonical
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SealError {
    Malformed,
    BadSignature,
    WrongContext,
    Need,
}

/// Resolves a grant in exactly the signed prefix, not against current membership.
/// Unknown prefix is `Need`; a known prefix that does not authorize this grant
/// is `WrongContext`. Present-day cutoff disposition is a separate check.
pub(crate) trait TrustPrefixLookup {
    fn check_grant(
        &self,
        head: ControlId,
        grant: GrantId,
        author: DeviceId,
    ) -> Result<(), SealError>;
}

/// Callers cannot supply their own unchecked trust resolver outside this crate.
pub struct SealContext<'a> {
    topic: [u8; 32],
    activation: [u8; 32],
    trust: &'a dyn TrustPrefixLookup,
    // One successful Ed25519 check. No authorization or causal results are cached.
    verified_envelope: Cell<Option<blake3::Hash>>,
}

impl<'a> SealContext<'a> {
    // Used by the strict trust lane once it installs a checked pin and prefix.
    #[allow(dead_code)]
    pub(crate) fn new(
        topic: [u8; 32],
        activation: [u8; 32],
        trust: &'a dyn TrustPrefixLookup,
    ) -> Self {
        Self {
            topic,
            activation,
            trust,
            verified_envelope: Cell::new(None),
        }
    }
}

type WireSignature = ([u8; 32], [u8; 32]);
type Envelope = (SealBody, WireSignature);

fn body_id(body: &SealBody) -> Result<SealId, SealError> {
    let bytes = postcard::to_allocvec(&(BODY_DOMAIN, body)).map_err(|_| SealError::Malformed)?;
    Ok(SealId(*blake3::hash(&bytes).as_bytes()))
}

fn signature_message(id: SealId) -> Result<Vec<u8>, SealError> {
    postcard::to_allocvec(&(SIGNATURE_DOMAIN, id)).map_err(|_| SealError::Malformed)
}

/// Sign a local draft. Only checking the resulting bytes confers authorization.
pub fn sign_range(key: &DeviceKey, body: SealBody) -> Result<Vec<u8>, SealError> {
    if key.id() != body.author {
        return Err(SealError::WrongContext);
    }
    validate_body(&body)?;
    // The size includes both fixed signature halves, irrespective of their values.
    let mut bytes = postcard::to_allocvec(&(&body, ([0u8; 32], [0u8; 32])))
        .map_err(|_| SealError::Malformed)?;
    if bytes.len() > MAX_RANGE_BYTES {
        return Err(SealError::Malformed);
    }
    let signature = key.sign(&signature_message(body_id(&body)?)?);
    let offset = bytes.len() - signature.len();
    bytes[offset..].copy_from_slice(&signature);
    Ok(bytes)
}

pub fn check_range(bytes: &[u8], context: &SealContext<'_>) -> Result<CheckedSeal, SealError> {
    if bytes.len() > MAX_RANGE_BYTES {
        return Err(SealError::Malformed);
    }
    let (envelope, remaining) =
        postcard::take_from_bytes::<Envelope>(bytes).map_err(|_| SealError::Malformed)?;
    if !remaining.is_empty()
        || postcard::to_allocvec(&envelope).map_err(|_| SealError::Malformed)? != bytes
    {
        return Err(SealError::Malformed);
    }
    let (body, (low, high)) = envelope;
    validate_body(&body)?;
    if body.topic != context.topic || body.activation != context.activation {
        return Err(SealError::WrongContext);
    }
    let id = body_id(&body)?;
    let envelope_hash = blake3::hash(bytes);
    if context.verified_envelope.get() != Some(envelope_hash) {
        let mut signature = [0; 64];
        signature[..32].copy_from_slice(&low);
        signature[32..].copy_from_slice(&high);
        if !identity::verify(&body.author, &signature_message(id)?, &signature) {
            return Err(SealError::BadSignature);
        }
        context.verified_envelope.set(Some(envelope_hash));
    }
    context
        .trust
        .check_grant(body.trust_head, body.grant, body.author)?;
    Ok(CheckedSeal {
        id,
        body,
        canonical: bytes.to_vec(),
    })
}

pub(crate) fn valid_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() <= MAX_PATH_BYTES
        && !bytes.contains(&0)
        && !bytes.contains(&b'\\')
        && !matches!(bytes, [letter, b':', ..] if letter.is_ascii_alphabetic())
        && path
            .split('/')
            .all(|component| !component.is_empty() && !component.starts_with('.'))
}

fn validate_body(body: &SealBody) -> Result<(), SealError> {
    if !valid_path(&body.path)
        || body.parents.len() > MAX_RANGE_PARENTS
        || !strictly_sorted(&body.parents)
        || (body.generation == GenerationRef::New) != matches!(body.payload, EditPayload::Create)
    {
        return Err(SealError::Malformed);
    }

    let path = &body.path;
    let count = match &body.payload {
        EditPayload::Create => 1,
        EditPayload::Delete if !sync::is_wal_path(path) => 1,
        EditPayload::Restore(ids)
            if !sync::is_wal_path(path) && !ids.is_empty() && strictly_sorted(ids) =>
        {
            1
        }
        EditPayload::Text(steps) if sync::is_text_path(path) && valid_text(steps) => steps.len(),
        EditPayload::File(blob)
            if !sync::is_wal_path(path)
                && !sync::is_image_path(path)
                && !sync::is_record_path(path)
                && !sync::is_text_path(path)
                && blob.pieces.iter().all(valid_object)
                && blob
                    .pieces
                    .iter()
                    .map(|piece| u64::from(piece.len))
                    .sum::<u64>()
                    == blob.len =>
        {
            1
        }
        EditPayload::Fields(fields) if sync::is_record_path(path) && valid_fields(fields) => {
            fields.len()
        }
        EditPayload::Image(ops) if sync::is_image_path(path) && valid_image(ops) => ops.len(),
        EditPayload::Wal(ops) if sync::is_wal_path(path) && ops.iter().all(valid_wal) => ops.len(),
        _ => return Err(SealError::Malformed),
    };
    if count != usize::from(body.count) || !(1..=MAX_RANGE_OPS).contains(&count) {
        return Err(SealError::Malformed);
    }
    Ok(())
}

fn strictly_sorted<T: Ord>(items: &[T]) -> bool {
    items.windows(2).all(|pair| pair[0] < pair[1])
}

fn valid_object(object: &ObjectRef) -> bool {
    valid_object_length(object.len)
}

fn valid_object_length(len: u32) -> bool {
    (1..=MAX_OBJECT_BYTES).contains(&len)
}

fn valid_text(steps: &[TextStep]) -> bool {
    let mut next_scalar = 0u32;
    steps.iter().all(|step| match step {
        TextStep::Insert {
            first_scalar, text, ..
        } => {
            if *first_scalar != next_scalar || text.is_empty() {
                return false;
            }
            let Ok(len) = u32::try_from(text.chars().count()) else {
                return false;
            };
            let Some(end) = next_scalar.checked_add(len) else {
                return false;
            };
            next_scalar = end;
            true
        }
        TextStep::Delete { targets } => {
            !targets.is_empty()
                && targets
                    .iter()
                    .all(|span| span.len != 0 && span.first_scalar.checked_add(span.len).is_some())
        }
    })
}

fn valid_fields(fields: &[FieldOp]) -> bool {
    fields.windows(2).all(|pair| pair[0].key < pair[1].key)
        && fields.iter().all(|op| {
            record::valid_entry(
                &op.key,
                &record::Field {
                    value: op.value.clone(),
                    version: 0,
                },
            )
        })
}

fn valid_image(ops: &[ImageOp]) -> bool {
    let mut prior = None;
    ops.iter().enumerate().all(|(index, op)| match op {
        ImageOp::Dims { width, height } => {
            index == 0
                && (1..=image::MAX_SIDE).contains(width)
                && (1..=image::MAX_SIDE).contains(height)
                && u64::from(*width) * u64::from(*height) <= image::MAX_PIXELS
        }
        ImageOp::Tile { x, y, png } => {
            let coord = (*x, *y);
            let ordered = prior.replace(coord).is_none_or(|previous| previous < coord);
            ordered
                && u32::from(*x) * image::TILE < image::MAX_SIDE
                && u32::from(*y) * image::TILE < image::MAX_SIDE
                && valid_object(png)
        }
    })
}

fn valid_wal(op: &WalOp) -> bool {
    op.deps.len() <= wal::WAL_MAX_DEPS
        && strictly_sorted(&op.deps)
        && wal::valid_payload(&op.payload)
}

// Unlike Vec's default visitor, never reserve based on an untrusted length
// prefix. All items using this visitor consume at least one wire byte.
fn bounded_vec<'de, D, T, const LIMIT: usize>(decoder: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Visitor<T, const LIMIT: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const LIMIT: usize> de::Visitor<'de> for Visitor<T, LIMIT> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "a sequence with at most {LIMIT} items")
        }

        fn visit_seq<A: de::SeqAccess<'de>>(
            self,
            mut sequence: A,
        ) -> Result<Self::Value, A::Error> {
            if sequence.size_hint().is_some_and(|len| len > LIMIT) {
                return Err(de::Error::custom("sequence length exceeds seal limit"));
            }
            let mut items = Vec::new();
            while let Some(item) = sequence.next_element()? {
                if items.len() == LIMIT {
                    return Err(de::Error::custom("sequence length exceeds seal limit"));
                }
                items.push(item);
            }
            Ok(items)
        }
    }
    decoder.deserialize_seq(Visitor::<T, LIMIT>(PhantomData))
}

fn wire_vec<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    decoder: D,
) -> Result<Vec<T>, D::Error> {
    bounded_vec::<D, T, MAX_RANGE_BYTES>(decoder)
}

#[cfg(test)]
mod tests;
