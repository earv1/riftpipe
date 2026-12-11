use super::*;
use data_encoding::HEXLOWER;

const TOPIC: [u8; 32] = [1; 32];
const ACTIVATION: [u8; 32] = [2; 32];
const HEAD: ControlId = ControlId([3; 32]);
const GRANT: GrantId = GrantId([4; 32]);
const FIRST: SealId = SealId([5; 32]);
const SECOND: SealId = SealId([6; 32]);

struct Prefix {
    author: DeviceId,
    decision: Cell<Result<(), SealError>>,
}

impl TrustPrefixLookup for Prefix {
    fn check_grant(
        &self,
        head: ControlId,
        grant: GrantId,
        author: DeviceId,
    ) -> Result<(), SealError> {
        if head != HEAD {
            return Err(SealError::Need);
        }
        if grant != GRANT || author != self.author {
            return Err(SealError::WrongContext);
        }
        self.decision.get()
    }
}

fn signer() -> DeviceKey {
    DeviceKey::from_seed(&[7; 32])
}

fn prefix(key: &DeviceKey) -> Prefix {
    Prefix {
        author: key.id(),
        decision: Cell::new(Ok(())),
    }
}

fn draft(path: &str, generation: GenerationRef, count: u16, payload: EditPayload) -> SealBody {
    SealBody {
        topic: TOPIC,
        activation: ACTIVATION,
        author: signer().id(),
        trust_head: HEAD,
        grant: GRANT,
        nonce: [8; 16],
        path: path.into(),
        generation,
        parents: vec![FIRST, SECOND],
        count,
        payload,
    }
}

fn text_draft() -> SealBody {
    draft(
        "cards/example.md",
        GenerationRef::Baseline,
        2,
        EditPayload::Text(vec![
            TextStep::Insert {
                raw_pos: 130,
                first_scalar: 0,
                text: "a☂".into(),
            },
            TextStep::Delete {
                targets: vec![CharSpan {
                    source: FIRST,
                    first_scalar: 12,
                    len: 3,
                }],
            },
        ]),
    )
}

fn variants() -> [(&'static str, SealBody); 8] {
    let piece = ObjectRef {
        hash: [9; 32],
        len: 513,
    };
    let existing = GenerationRef::Existing(FIRST);
    [
        (
            "create",
            draft("card.md", GenerationRef::New, 1, EditPayload::Create),
        ),
        ("text", text_draft()),
        (
            "file",
            draft(
                "photo.jpg",
                existing,
                1,
                EditPayload::File(BlobRef {
                    len: 513,
                    pieces: vec![piece],
                }),
            ),
        ),
        (
            "fields",
            draft(
                "cards/1/row.toml",
                existing,
                2,
                EditPayload::Fields(vec![
                    FieldOp {
                        key: "a".into(),
                        value: Some("value".into()),
                    },
                    FieldOp {
                        key: "b".into(),
                        value: None,
                    },
                ]),
            ),
        ),
        (
            "image",
            draft(
                "photo.PNG",
                existing,
                2,
                EditPayload::Image(vec![
                    ImageOp::Dims {
                        width: 300,
                        height: 200,
                    },
                    ImageOp::Tile {
                        x: 2,
                        y: 1,
                        png: piece,
                    },
                ]),
            ),
        ),
        (
            "wal",
            draft(
                "activity.wal",
                existing,
                1,
                EditPayload::Wal(vec![WalOp {
                    deps: vec![OpId(FIRST, 255)],
                    payload: b"frame".to_vec(),
                }]),
            ),
        ),
        ("delete", draft("card.md", existing, 1, EditPayload::Delete)),
        (
            "restore",
            draft(
                "card.md",
                existing,
                1,
                EditPayload::Restore(vec![FIRST, SECOND]),
            ),
        ),
    ]
}

fn split_signature(bytes: &[u8]) -> WireSignature {
    let first = bytes.len() - 64;
    (
        bytes[first..first + 32].try_into().unwrap(),
        bytes[first + 32..].try_into().unwrap(),
    )
}

#[test]
fn seal_object_ref_is_typed_bounded_and_pinned() {
    let bytes = b"fixture object";
    let blob = object_ref(ObjectKind::BlobPiece, bytes).unwrap();
    assert_eq!(blob.len, 14);
    assert_eq!(
        HEXLOWER.encode(&blob.hash),
        "0859f23191b2e4103a56a5261e498cac9676ef229b3eb37baf9ce5b1332f1da7"
    );
    let png = object_ref(ObjectKind::Png, bytes).unwrap();
    assert_eq!(png.len, blob.len);
    assert_ne!(png.hash, blob.hash);
    assert_eq!(
        HEXLOWER.encode(&png.hash),
        "92a9ecd125659c361b9201b3a7fa64c5f789b17eb5c92791b936a03e838cd1a6"
    );

    for kind in [ObjectKind::BlobPiece, ObjectKind::Png] {
        assert_eq!(object_ref(kind, &[]), Err(SealError::Malformed));
        assert_eq!(object_ref(kind, &[0]).unwrap().len, 1);
        let limit = vec![0; MAX_OBJECT_BYTES as usize];
        assert_eq!(object_ref(kind, &limit).unwrap().len, MAX_OBJECT_BYTES);
        let oversized = vec![0; MAX_OBJECT_BYTES as usize + 1];
        assert_eq!(object_ref(kind, &oversized), Err(SealError::Malformed));
    }
}

#[test]
fn seal_agent_encoding_is_pinned_and_is_a_valid_wal_writer() {
    let id = SealId(std::array::from_fn(|i| i as u8));
    let agent = id.agent();
    assert_eq!(
        agent,
        "s8-aaaqeayeaudaocajbifqydiob4ibceqtcqkrmfyydenbwha5dypq"
    );
    assert_eq!(agent.len(), 55);
    assert!(wal::valid_writer(&agent));
}

#[test]
fn seal_signature_message_is_not_a_legacy_sync_message() {
    let message = signature_message(FIRST).unwrap();
    assert_eq!(message[0], 26);
    assert!(postcard::from_bytes::<sync::SyncMsg>(&message).is_err());
}

#[test]
fn seal_wire_bytes_are_pinned() {
    let key = signer();
    let trust = prefix(&key);
    let context = SealContext::new(TOPIC, ACTIVATION, &trust);
    let mut lines = Vec::new();
    for (label, body) in variants() {
        let bytes = sign_range(&key, body.clone()).unwrap();
        let checked = check_range(&bytes, &context).unwrap();
        assert_eq!(checked.body(), &body);
        assert_eq!(checked.canonical(), bytes);
        lines.push(format!(
            "{label} {} {}",
            HEXLOWER.encode(&checked.id().0),
            HEXLOWER.encode(&bytes)
        ));
    }
    let actual = lines.join("\n");
    let pinned = include_str!("../../tests/fixtures/seal_v8/envelopes.txt").trim_end();
    assert!(actual == pinned, "wire fixture differs:\n{actual}");
}

#[test]
fn seal_rejects_mutated_signed_body() {
    let key = signer();
    let trust = prefix(&key);
    let context = SealContext::new(TOPIC, ACTIVATION, &trust);
    let body = text_draft();
    let original = sign_range(&key, body.clone()).unwrap();
    let signature = split_signature(&original);
    assert!(check_range(&original, &context).is_ok());

    type Mutation = (fn(&mut SealBody), SealError);
    let mutations: &[Mutation] = &[
        (|body| body.topic[0] ^= 1, SealError::WrongContext),
        (|body| body.activation[0] ^= 1, SealError::WrongContext),
        (|body| body.path.push_str(".md"), SealError::BadSignature),
        (|body| body.grant.0[0] ^= 1, SealError::BadSignature),
        (
            |body| body.author = DeviceKey::from_seed(&[19; 32]).id(),
            SealError::BadSignature,
        ),
        (|body| body.trust_head.0[0] ^= 1, SealError::BadSignature),
        (|body| body.nonce[0] ^= 1, SealError::BadSignature),
        (
            |body| body.parents.pop().map(drop).unwrap(),
            SealError::BadSignature,
        ),
        (|body| body.parents.swap(0, 1), SealError::Malformed),
        (|body| body.count += 1, SealError::Malformed),
        (
            |body| body.generation = GenerationRef::Existing(FIRST),
            SealError::BadSignature,
        ),
        (
            |body| {
                if let EditPayload::Text(steps) = &mut body.payload {
                    steps.swap(0, 1);
                }
            },
            SealError::BadSignature,
        ),
    ];
    for &(mutate, expected) in mutations {
        let mut changed = body.clone();
        mutate(&mut changed);
        let tampered = postcard::to_allocvec(&(changed, signature)).unwrap();
        assert_eq!(check_range(&tampered, &context), Err(expected));
    }
}

#[test]
fn seal_requires_exact_authorized_prefix_and_pin() {
    let key = signer();
    let trust = prefix(&key);
    let context = SealContext::new(TOPIC, ACTIVATION, &trust);
    let good = sign_range(&key, text_draft()).unwrap();
    assert_eq!(
        check_range(&good, &SealContext::new([0; 32], ACTIVATION, &trust)),
        Err(SealError::WrongContext)
    );
    assert_eq!(
        check_range(&good, &SealContext::new(TOPIC, [0; 32], &trust)),
        Err(SealError::WrongContext)
    );

    let mut unknown_head = text_draft();
    unknown_head.trust_head = ControlId([0; 32]);
    assert_eq!(
        check_range(&sign_range(&key, unknown_head).unwrap(), &context),
        Err(SealError::Need)
    );

    let mut wrong_grant = text_draft();
    wrong_grant.grant = GrantId([0; 32]);
    assert_eq!(
        check_range(&sign_range(&key, wrong_grant).unwrap(), &context),
        Err(SealError::WrongContext)
    );

    let mut wrong_author = text_draft();
    let other_key = DeviceKey::from_seed(&[19; 32]);
    wrong_author.author = other_key.id();
    assert_eq!(
        sign_range(&key, wrong_author.clone()),
        Err(SealError::WrongContext)
    );
    assert_eq!(
        check_range(&sign_range(&other_key, wrong_author).unwrap(), &context),
        Err(SealError::WrongContext)
    );
}

#[test]
fn seal_cache_is_exact_envelope_not_seal_id_or_authorization() {
    let key = signer();
    let trust = prefix(&key);
    let context = SealContext::new(TOPIC, ACTIVATION, &trust);
    let body = text_draft();
    let first = sign_range(&key, body.clone()).unwrap();
    let checked = check_range(&first, &context).unwrap();
    assert_eq!(context.verified_envelope.get(), Some(blake3::hash(&first)));

    let mut invalid = first.clone();
    *invalid.last_mut().unwrap() ^= 1;
    assert_eq!(
        check_range(&invalid, &context),
        Err(SealError::BadSignature)
    );
    assert_eq!(context.verified_envelope.get(), Some(blake3::hash(&first)));

    let signature = HEXLOWER
        .decode(
            include_str!("../../tests/fixtures/seal_v8/alternate-signature.txt")
                .trim()
                .as_bytes(),
        )
        .unwrap();
    let offset = first.len() - 64;
    let mut second = first.clone();
    second[offset..].copy_from_slice(&signature);
    assert_ne!(first, second);
    let checked_second = check_range(&second, &context).unwrap();
    assert_eq!(checked_second.id(), checked.id());
    assert_eq!(checked_second.canonical(), second);
    assert_eq!(context.verified_envelope.get(), Some(blake3::hash(&second)));
    assert_eq!(
        check_range(&invalid, &context),
        Err(SealError::BadSignature)
    );

    trust.decision.set(Err(SealError::Need));
    assert_eq!(check_range(&second, &context), Err(SealError::Need));
    trust.decision.set(Err(SealError::WrongContext));
    assert_eq!(check_range(&second, &context), Err(SealError::WrongContext));
}

#[test]
fn seal_rejects_noncanonical_or_incomplete_encoding() {
    let key = signer();
    let trust = prefix(&key);
    let context = SealContext::new(TOPIC, ACTIVATION, &trust);
    let mut bytes = sign_range(&key, text_draft()).unwrap();
    let path_prefix = 5 * 32 + 16;

    // Replace the one-byte path length with the same length in two bytes.
    let mut nonminimal = bytes.clone();
    nonminimal[path_prefix] |= 0x80;
    nonminimal.insert(path_prefix + 1, 0);
    assert_eq!(
        check_range(&nonminimal, &context),
        Err(SealError::Malformed)
    );

    let mut invalid_utf8 = bytes.clone();
    invalid_utf8[path_prefix + 1] = 0xff;
    assert_eq!(
        check_range(&invalid_utf8, &context),
        Err(SealError::Malformed)
    );
    assert_eq!(
        check_range(&bytes[..bytes.len() - 1], &context),
        Err(SealError::Malformed)
    );
    bytes.push(0);
    assert_eq!(check_range(&bytes, &context), Err(SealError::Malformed));
}

#[test]
fn seal_rejects_huge_length_prefixes_without_items() {
    let key = signer();
    let trust = prefix(&key);
    let context = SealContext::new(TOPIC, ACTIVATION, &trust);
    let body = draft(
        "card.md",
        GenerationRef::Baseline,
        1,
        EditPayload::Restore(vec![FIRST]),
    );
    let header = postcard::to_allocvec(&(
        body.topic,
        body.activation,
        body.author,
        body.trust_head,
        body.grant,
        body.nonce,
        &body.path,
        body.generation,
    ))
    .unwrap();
    let huge_len = postcard::to_allocvec(&u32::MAX).unwrap();

    let mut huge_parents = header.clone();
    huge_parents.extend_from_slice(&huge_len);
    assert_eq!(
        check_range(&huge_parents, &context),
        Err(SealError::Malformed)
    );

    let mut huge_restore = header;
    // Parents, count, then the Restore discriminant and its declared ID count.
    huge_restore.extend(postcard::to_allocvec(&(&body.parents, body.count, 7u32)).unwrap());
    huge_restore.extend_from_slice(&huge_len);
    assert_eq!(
        check_range(&huge_restore, &context),
        Err(SealError::Malformed)
    );
}

fn raw_envelope(body: SealBody) -> Vec<u8> {
    postcard::to_allocvec(&(body, ([0u8; 32], [0u8; 32]))).unwrap()
}

#[test]
fn seal_enforces_byte_path_parent_and_operation_limits() {
    let key = signer();
    let trust = prefix(&key);
    let context = SealContext::new(TOPIC, ACTIVATION, &trust);
    let mut body = text_draft();
    body.count = 1;
    body.payload = EditPayload::Text(vec![TextStep::Insert {
        raw_pos: 0,
        first_scalar: 0,
        text: "x".repeat(MAX_RANGE_BYTES - 512),
    }]);
    let padding = MAX_RANGE_BYTES - raw_envelope(body.clone()).len();
    let EditPayload::Text(steps) = &mut body.payload else {
        unreachable!()
    };
    let TextStep::Insert { text, .. } = &mut steps[0] else {
        unreachable!()
    };
    text.push_str(&"x".repeat(padding));
    let exact = sign_range(&key, body.clone()).unwrap();
    assert_eq!(exact.len(), MAX_RANGE_BYTES);
    assert!(check_range(&exact, &context).is_ok());
    let EditPayload::Text(steps) = &mut body.payload else {
        unreachable!()
    };
    let TextStep::Insert { text, .. } = &mut steps[0] else {
        unreachable!()
    };
    text.push('é');
    assert_eq!(raw_envelope(body.clone()).len(), MAX_RANGE_BYTES + 2);
    assert_eq!(sign_range(&key, body.clone()), Err(SealError::Malformed));
    assert_eq!(
        check_range(&raw_envelope(body), &context),
        Err(SealError::Malformed)
    );

    let mut body = text_draft();
    body.path = format!("{}.md", "x".repeat(MAX_PATH_BYTES - 3));
    body.parents = (0..MAX_RANGE_PARENTS as u16)
        .map(|i| {
            let mut id = [0; 32];
            id[..2].copy_from_slice(&i.to_be_bytes());
            SealId(id)
        })
        .collect();
    let ops: Vec<_> = (0..MAX_RANGE_OPS as u32)
        .map(|i| TextStep::Insert {
            raw_pos: i,
            first_scalar: i,
            text: "x".into(),
        })
        .collect();
    body.count = MAX_RANGE_OPS as u16;
    body.payload = EditPayload::Text(ops);
    assert!(check_range(&sign_range(&key, body.clone()).unwrap(), &context).is_ok());

    let mut over_path = body.clone();
    over_path.path.insert(0, 'x');
    assert_eq!(
        check_range(&raw_envelope(over_path), &context),
        Err(SealError::Malformed)
    );
    let mut over_parents = body.clone();
    over_parents.parents.push(SealId([255; 32]));
    assert_eq!(
        check_range(&raw_envelope(over_parents), &context),
        Err(SealError::Malformed)
    );
    body.count += 1;
    let EditPayload::Text(steps) = &mut body.payload else {
        unreachable!()
    };
    steps.push(TextStep::Insert {
        raw_pos: 256,
        first_scalar: 256,
        text: "x".into(),
    });
    assert_eq!(
        check_range(&raw_envelope(body), &context),
        Err(SealError::Malformed)
    );
}

#[test]
fn seal_rejects_malformed_paths_and_payload_shapes() {
    let key = signer();
    let trust = prefix(&key);
    let context = SealContext::new(TOPIC, ACTIVATION, &trust);
    for path in [
        "",
        "a//b.md",
        "/a.md",
        "a.md/",
        "C:/a.md",
        "c:a.md",
        "a/./b.md",
        "a/../b.md",
        ".a/b.md",
        "a\\b.md",
        "a\0.md",
        "a.bin",
    ] {
        let mut body = text_draft();
        body.path = path.into();
        assert_eq!(
            check_range(&raw_envelope(body), &context),
            Err(SealError::Malformed),
            "{path:?}"
        );
    }

    let bad_object = ObjectRef {
        hash: [0; 32],
        len: MAX_OBJECT_BYTES + 1,
    };
    let good_object = ObjectRef {
        len: MAX_OBJECT_BYTES,
        ..bad_object
    };
    let cases = [
        ("x.md", 1, EditPayload::Create),
        (
            "x.md",
            1,
            EditPayload::Text(vec![TextStep::Delete {
                targets: vec![CharSpan {
                    source: FIRST,
                    first_scalar: u32::MAX,
                    len: 1,
                }],
            }]),
        ),
        (
            "x.md",
            1,
            EditPayload::Text(vec![TextStep::Insert {
                raw_pos: 0,
                first_scalar: 1,
                text: "x".into(),
            }]),
        ),
        (
            "x.bin",
            1,
            EditPayload::File(BlobRef {
                len: u64::from(bad_object.len),
                pieces: vec![bad_object],
            }),
        ),
        (
            "x.bin",
            1,
            EditPayload::File(BlobRef {
                len: 0,
                pieces: vec![good_object],
            }),
        ),
        (
            "row.toml",
            2,
            EditPayload::Fields(vec![
                FieldOp {
                    key: "a".into(),
                    value: None
                };
                2
            ]),
        ),
        (
            "row.toml",
            1,
            EditPayload::Fields(vec![FieldOp {
                key: "a".into(),
                value: Some("b\nc".into()),
            }]),
        ),
        (
            "x.png",
            1,
            EditPayload::Image(vec![ImageOp::Tile {
                x: 256,
                y: 0,
                png: good_object,
            }]),
        ),
        (
            "x.png",
            1,
            EditPayload::Image(vec![ImageOp::Dims {
                width: image::MAX_SIDE,
                height: image::MAX_SIDE,
            }]),
        ),
        (
            "x.png",
            2,
            EditPayload::Image(vec![
                ImageOp::Tile {
                    x: 0,
                    y: 0,
                    png: good_object,
                },
                ImageOp::Dims {
                    width: 64,
                    height: 64,
                },
            ]),
        ),
        (
            "x.wal",
            1,
            EditPayload::Wal(vec![WalOp {
                deps: vec![OpId(FIRST, 0); 2],
                payload: vec![],
            }]),
        ),
        (
            "x.wal",
            1,
            EditPayload::Wal(vec![WalOp {
                deps: vec![],
                payload: vec![b'x'; wal::WAL_MAX_PAYLOAD + 1],
            }]),
        ),
        (
            "x.wal",
            1,
            EditPayload::Wal(vec![WalOp {
                deps: vec![],
                payload: b"a\nb".to_vec(),
            }]),
        ),
        ("x.wal", 1, EditPayload::Delete),
        ("x.md", 1, EditPayload::Restore(vec![SECOND, FIRST])),
        ("x.md", 1, EditPayload::Restore(vec![FIRST, FIRST])),
        ("x.md", 1, EditPayload::Restore(vec![])),
    ];
    for (path, count, payload) in cases {
        let body = draft(path, GenerationRef::Baseline, count, payload);
        assert_eq!(
            check_range(&raw_envelope(body.clone()), &context),
            Err(SealError::Malformed),
            "{body:?}"
        );
    }
}
