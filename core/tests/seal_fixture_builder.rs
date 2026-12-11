#![cfg(feature = "test-support")]

use riftpipe_core::seal::{ControlId, EditPayload, GenerationRef, GrantId, SealError};
use riftpipe_core::test_support::SealFixtureBuilder;

#[test]
fn seal_fixture_builder_checks_signed_drafts_and_received_bytes() {
    let builder = SealFixtureBuilder::default();
    let draft = builder.draft("board.md", GenerationRef::New, 1, EditPayload::Create);
    let checked = builder.build(draft.clone()).unwrap();
    assert_eq!(checked.body(), &draft);
    assert_eq!(builder.check(checked.canonical()).unwrap(), checked);

    let mut appended = checked.canonical().to_vec();
    appended.push(0);
    assert_eq!(builder.check(&appended), Err(SealError::Malformed));
    let mut tampered = checked.canonical().to_vec();
    *tampered.last_mut().unwrap() ^= 1;
    assert_eq!(builder.check(&tampered), Err(SealError::BadSignature));

    let mut wrong_grant = draft.clone();
    wrong_grant.grant = GrantId([255; 32]);
    assert!(builder.sign(wrong_grant.clone()).is_ok());
    assert_eq!(builder.build(wrong_grant), Err(SealError::WrongContext));
    let mut wrong_path = draft;
    wrong_path.path = "../board.md".into();
    assert_eq!(builder.build(wrong_path), Err(SealError::Malformed));
}

#[test]
fn seal_fixture_builder_rejects_wrong_pin_and_needs_unknown_prefix() {
    let builder = SealFixtureBuilder::default();
    let draft = builder.draft("board.md", GenerationRef::New, 1, EditPayload::Create);

    let mut wrong_topic = draft.clone();
    wrong_topic.topic[0] ^= 1;
    let mut wrong_activation = draft.clone();
    wrong_activation.activation[0] ^= 1;
    let mut unknown_head = draft;
    unknown_head.trust_head = ControlId([255; 32]);

    for (body, expected) in [
        (wrong_topic, SealError::WrongContext),
        (wrong_activation, SealError::WrongContext),
        (unknown_head, SealError::Need),
    ] {
        let bytes = builder.sign(body.clone()).unwrap();
        assert_eq!(builder.check(&bytes), Err(expected));
        assert_eq!(builder.build(body), Err(expected));
    }
}
