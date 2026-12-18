use super::auth::{Accepted, Auth};
use super::store::{trust_action, TrustAction};
use riftpipe_core::security::identity::BoardBinding;
use riftpipe_core::security::passkey::{PasskeyAssertion, PasskeyCredential};
use riftpipe_core::sync::{MeshMsg, SyncMsg};
use std::cell::RefCell;
use std::rc::Rc;

mod auth;
mod mesh_session;
mod trust_recovery;

/// Writes collected from a [`GossipTreeSync`]'s `on_change` callback, for assertions.
type Collected = Rc<RefCell<Vec<(String, Vec<u8>)>>>;


async fn sleep_ms(ms: u32) {
    gloo_timers::future::TimeoutFuture::new(ms).await;
}

/// `MeshMsg` isn't `Clone`: copy one through its wire encoding.
fn dup(m: &MeshMsg) -> MeshMsg {
    postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()
}

/// Deliver every message `acc` wants broadcast to `to`, in order.
fn deliver(acc: &Accepted, to: &mut Auth) {
    for m in &acc.send {
        to.accept(dup(m));
    }
}

fn lww(p: &str) -> SyncMsg {
    SyncMsg::Lww { path: p.into(), version: 1, bytes: b"1".to_vec() }
}


/// device in `others` sees the claim and the grant.
fn claim_and_grant(a: &mut Auth, m: &mut Auth, others: &mut [&mut Auth]) {
    let claim = a.lock_as_author().expect("unclaimed board locks");
    deliver(&claim, m);
    for o in others.iter_mut() {
        deliver(&claim, o);
    }
    a.accept(m.request_access("").expect("m asks"));
    let g = a.make_grant(m.my_id()).expect("owner grants m");
    deliver(&g, m);
    for o in others.iter_mut() {
        deliver(&g, o);
    }
    assert!(m.authorized() && m.can_read(), "m is a wrapped member");
}

/// Deliver every message `acc` wants broadcast to `to` as a browser session takes it in:
/// trust entries through the IDB-authoritative trust path (`update_trust_locked`), the rest
/// through `Auth::accept`.
async fn hear(binding: BoardBinding, to: &Rc<RefCell<Auth>>, session: &Rc<()>, acc: &Accepted) {
    let sy = Rc::new(RefCell::new(riftpipe_core::sync::Syncer::new("hear")));
    for m in &acc.send {
        match dup(m) {
            MeshMsg::Trust(e) => {
                trust_action(binding, to.clone(), sy.clone(), Rc::downgrade(session), TrustAction::Receive(e))
                    .await
                    .expect("trust saved");
            }
            other => {
                to.borrow_mut().accept(other);
            }
        }
    }
}

fn soft_passkey(seed: u8, rp: &str) -> (p256::ecdsa::SigningKey, PasskeyCredential) {
    let sk = p256::ecdsa::SigningKey::from_slice(&[seed; 32]).unwrap();
    let point = p256::ecdsa::VerifyingKey::from(&sk).to_sec1_point(false);
    let cred = PasskeyCredential {
        id: vec![seed; 16],
        alg: riftpipe_core::security::passkey::ALG_ES256,
        public_key: point.as_bytes().to_vec(),
        rp_id: rp.into(),
    };
    (sk, cred)
}
fn soft_assert(sk: &p256::ecdsa::SigningKey, rp: &str, challenge: &[u8]) -> PasskeyAssertion {
    use p256::ecdsa::signature::Signer as _;
    let mut ad = riftpipe_core::security::passkey::rp_id_hash(rp).to_vec();
    ad.extend_from_slice(&[0x05, 0, 0, 0, 0]);
    let cdj = format!(
        r#"{{"type":"webauthn.get","challenge":"{}","origin":"http://{rp}","crossOrigin":false}}"#,
        riftpipe_core::security::passkey::b64url(challenge)
    )
    .into_bytes();
    let sig: p256::ecdsa::Signature = sk.sign(&riftpipe_core::security::passkey::assertion_message(&ad, &cdj));
    PasskeyAssertion { authenticator_data: ad, client_data_json: cdj, signature: sig.to_der().as_bytes().to_vec() }
}

