use std::{cell::RefCell, future::Future, rc::Rc};

use js_sys::{Function, Promise, Reflect};
use riftpipe_core::{
    security::identity::{DeviceId, DeviceKey, TrustLog},
    sync::{
        recovery::{LateCut, RecoveryState, RevokeIntent},
        DurablePath, SyncMsg, Syncer,
    },
};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::storage::opfs;

use super::{
    in_flight_empty,
    locks::{error, lock_name, navigator_locks},
    read_fenced_text_with_hooks, unlocked_read_fallbacks, unlocked_read_hits, with_recovery_lock,
    SessionRebirths, TextInput, TextOutcome,
};

mod fenced_read;
mod locks_and_idb;
mod text;

fn cut_intent(key: &DeviceKey, target: DeviceId, nonce: u8) -> RevokeIntent {
    RevokeIntent::new(
        key.revoke(target, [nonce; 16]),
        LateCut {
            device: target,
            paths: Default::default(),
        },
    )
}

fn append_cut(
    state: &mut RecoveryState,
    key: &DeviceKey,
    target: DeviceId,
    nonce: u8,
) -> Result<[u8; 32], JsValue> {
    let intent = cut_intent(key, target, nonce);
    let id = intent.id;
    state
        .prepare_revoke(intent, &TrustLog::new())
        .map_err(error)?;
    state.finish_revoke(id).map_err(error)?;
    Ok(id)
}

async fn assert_waiting_for_recovery_lock(locks: &JsValue, topic: &[u8; 32]) {
    let query: Function = Reflect::get(locks, &"query".into())
        .unwrap()
        .dyn_into()
        .unwrap();
    let expected = lock_name(topic);
    for _ in 0..50 {
        let snapshot = JsFuture::from(Promise::resolve(&query.call0(locks).unwrap()))
            .await
            .unwrap();
        let pending = js_sys::Array::from(&Reflect::get(&snapshot, &"pending".into()).unwrap());
        if pending.iter().any(|entry| {
            Reflect::get(&entry, &"name".into()).unwrap().as_string().as_deref()
                == Some(expected.as_str())
        }) {
            return;
        }
        gloo_timers::future::TimeoutFuture::new(5).await;
    }
    panic!("sibling must be queued while the recovery operation holds the lock");
}

const CARD: &str = "card.md";
const OLD: &str = "hello world\n";

async fn run(
    topic: [u8; 32],
    device: DeviceId,
    writer: &str,
    input: TextInput,
    lease: bool,
) -> TextOutcome {
    let writer = writer.to_owned();
    with_recovery_lock(topic, move |lock| async move {
        Ok(lock
            .resume_text_locked(
                device,
                &writer,
                CARD,
                input,
                lease,
                &SessionRebirths::default(),
            )
            .await)
    })
    .await
    .unwrap()
}

fn delta(s: &Syncer) -> SyncMsg {
    s.current_path_reply(CARD)
        .into_iter()
        .find(|m| matches!(m, SyncMsg::TextDelta { .. }))
        .unwrap()
}

async fn seed_clean_card(topic: [u8; 32], device: DeviceId, path: &str, content: &str) -> DurablePath {
    let mut s = Syncer::new("seed");
    s.local_text(path, content).unwrap();
    let rec = s.durable(path).unwrap();
    let path = path.to_owned();
    let content = content.to_owned();
    let rec_clone = rec.clone();
    with_recovery_lock(topic, move |lock| async move {
        lock.update(device, |_| Ok(())).await?;
        opfs::write_record_checked(&topic, &rec_clone).await?;
        opfs::write_text_path_checked(&topic, &path, &content).await?;
        Ok(())
    })
    .await
    .unwrap();
    rec
}

async fn assert_direct_writer_fallback<F, Fut>(
    topic: [u8; 32],
    path: &str,
    expected: Option<&str>,
    expect_after_opfs: bool,
    after_r1_write: F,
) where
    F: FnOnce() -> Fut,
    Fut: Future<Output = ()>,
{
    let r1_ran = Rc::new(RefCell::new(false));
    let opfs_ran = Rc::new(RefCell::new(false));
    let before_fallbacks = unlocked_read_fallbacks(&topic);
    let before_hits = unlocked_read_hits(&topic);
    let got = read_fenced_text_with_hooks(
        navigator_locks(),
        topic,
        path.to_owned(),
        {
            let r1_ran = r1_ran.clone();
            async move {
                *r1_ran.borrow_mut() = true;
                after_r1_write().await;
            }
        },
        {
            let opfs_ran = opfs_ran.clone();
            async move {
                *opfs_ran.borrow_mut() = true;
            }
        },
    )
    .await;
    assert!(*r1_ran.borrow(), "after_r1 hook must fire");
    assert_eq!(*opfs_ran.borrow(), expect_after_opfs, "after_opfs expectation mismatch");
    assert_eq!(got.as_deref(), expected);
    assert_eq!(unlocked_read_fallbacks(&topic), before_fallbacks + 1);
    assert_eq!(unlocked_read_hits(&topic), before_hits);
    assert!(in_flight_empty(topic).await, "in_flight must be empty after write settles");
}

async fn spawn_lock_holder_iframe(name: &str, mode: &str) -> JsValue {
    let holder_fn = Function::new_with_args(
        "name, mode",
        r#"
        const frame = document.createElement('iframe');
        document.body.append(frame);
        const acquire = frame.contentWindow.eval(`(name, mode) => new Promise(held => {
            navigator.locks.request(name, { mode }, () => {
                held();
                return new Promise(() => {});
            }).catch(() => {});
        })`);
        return [frame, acquire(name, mode)];
    "#,
    );
    let arr: js_sys::Array = holder_fn
        .call2(&JsValue::NULL, &name.into(), &mode.into())
        .unwrap()
        .dyn_into()
        .unwrap();
    JsFuture::from(Promise::resolve(&arr.get(1))).await.unwrap();
    arr.get(0)
}

fn close_iframe(frame: &JsValue) {
    let _ = Function::new_with_args("frame", "frame.remove()").call1(&JsValue::NULL, frame);
}
