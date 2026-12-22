mod atomic_write;
mod auth_inbox;
mod auth_persist;
#[cfg(feature = "server")]
mod bundle;
mod directional_roles;
mod filter;
mod fs_watch;
mod recovery_fencing;
mod recovery_text;
mod rows_and_deletes;
mod sink;
mod stat_skip;
mod sync_io;
mod wal_append;

#[cfg(feature = "server")]
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::time::{sleep, timeout};

use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role, TrustEntry};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::sync::recovery::{Lookup, VisibleBase};
#[cfg(feature = "server")]
use riftpipe_core::sync::sign_inbox_overflow;
use riftpipe_core::sync::{
    is_text_path, DurableKind, DurablePath, HelloCmp, MeshMsg, SyncMsg,
};

use crate::net::{Result, Source};
use crate::security::auth_store;
use crate::sync::recovery;
use crate::sync::recovery::Barrier;

use super::auth::{hex32, RevokeStop};
use super::fs_watch::{record_path, rel_of, SAFETY_SCAN_SECS};
use super::wire::send_all;
use super::*;

/// A board of `tickets` tickets, each `tickets/tk_<i>/{row.toml,card.md,comments/<ts>__a.md}`.
fn ticket_board(tag: &str, tickets: usize) -> PathBuf {
    let d = dir(tag);
    for i in 0..tickets {
        let t = d.join(format!("tickets/tk_{i}"));
        std::fs::create_dir_all(t.join("comments")).unwrap();
        std::fs::write(t.join("row.toml"), format!("column = \"Todo\"\nposition = {i}\n")).unwrap();
        std::fs::write(t.join("card.md"), format!("# card {i}\n")).unwrap();
        std::fs::write(t.join("comments/1700000000000__a.md"), "looks good\n").unwrap();
    }
    d
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("riftpipe-tree-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

/// The version carried by `path`'s `Lww` in `msgs`.
fn lww_version(msgs: &[SyncMsg], path: &str) -> u64 {
    msgs.iter()
        .find_map(|m| match m {
            SyncMsg::Lww { path: p, version, .. } if p == path => Some(*version),
            _ => None,
        })
        .expect("an Lww for the path")
}

/// The origin carried by `path`'s `TextDelta` in `msgs`.
fn text_origin(msgs: &[SyncMsg], path: &str) -> Option<(String, usize)> {
    msgs.iter()
        .find_map(|m| match m {
            SyncMsg::TextDelta { path: p, origin, .. } if p == path => Some(origin.clone()),
            _ => None,
        })
        .expect("a TextDelta for the path")
}

/// A restricted-mode peer (`--restricted`) with the device key from `seed`.
fn restricted_peer(seed: u8) -> TreePeer {
    let mut p = TreePeer::new();
    p.set_identity(DeviceKey::from_seed(&[seed; 32]), true);
    p.set_board(BoardBinding::legacy(BOARD));
    p
}

/// What the mesh does when `joiner` meets `founder`: the keyless joiner's
/// signed request reaches the founder (who add-wraps it if granted), then the
/// founder's catch-up (trust log + epoch announces) reaches the joiner.
fn join(founder: &mut TreePeer, df: &Path, joiner: &mut TreePeer, dj: &Path) {
    let req = joiner.read_request().expect("keyless restricted joiner announces itself");
    founder.authorize_and_apply(req, df);
    for m in founder.auth_catchup() {
        joiner.authorize_and_apply(m, dj);
    }
}

fn lww(path: &str, bytes: &[u8]) -> SyncMsg {
    SyncMsg::Lww { path: path.into(), version: 1000, bytes: bytes.to_vec() }
}

/// Founder (seed 1) of a restricted board with Members seed 2 and seed 3,
/// both joined and wrapped into epoch 1.
fn restricted_board(tag: &str) -> (TreePeer, PathBuf, TreePeer, PathBuf, TreePeer, PathBuf) {
    use riftpipe_core::security::identity::Role;
    let founder_key = DeviceKey::from_seed(&[1u8; 32]);
    let (df, dm, dc) = (dir(&format!("{tag}-f")), dir(&format!("{tag}-m")), dir(&format!("{tag}-c")));
    let mut founder = restricted_peer(1);
    founder.set_board(BoardBinding::legacy(BOARD));
    founder.add_trust(founder_key.genesis());
    founder.add_trust(founder_key.grant(DeviceKey::from_seed(&[2u8; 32]).id(), Role::Member, [7u8; 16]));
    founder.add_trust(founder_key.grant(DeviceKey::from_seed(&[3u8; 32]).id(), Role::Member, [8u8; 16]));
    founder.startup();
    assert_eq!(founder.epoch_held(), Some(1), "the founder mints epoch 1 at startup");

    let (mut member, mut revokee) = (restricted_peer(2), restricted_peer(3));
    join(&mut founder, &df, &mut member, &dm);
    join(&mut founder, &df, &mut revokee, &dc);
    assert_eq!(member.epoch_held(), Some(1));
    assert_eq!(revokee.epoch_held(), Some(1));
    assert!(member.read_request().is_none(), "a wrapped peer stops asking");
    (founder, df, member, dm, revokee, dc)
}

/// The founder (seed 1) of a restricted board, holding epoch 1, no other members.
fn founder_peer() -> TreePeer {
    let mut f = restricted_peer(1);
    f.add_trust(DeviceKey::from_seed(&[1u8; 32]).genesis());
    f.startup();
    f
}

const ROW_P: &str = "tickets/r1/row.toml";

/// The fields of the `SyncMsg::Record` for `path` in `msgs`.
fn record_fields(msgs: &[SyncMsg], path: &str) -> Vec<(String, riftpipe_core::file_types::record::Field)> {
    msgs.iter()
        .find_map(|m| match m {
            SyncMsg::Record { path: p, fields } if p == path => Some(fields.clone()),
            _ => None,
        })
        .expect("a Record for the path")
}

fn write_row(d: &Path, bytes: &str) {
    let f = d.join(ROW_P);
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(f, bytes).unwrap();
}

const BOARD: [u8; 32] = [0x5b; 32];

/// The founder (seed 1) of a board set to Anyone-with-link Viewer, holding epoch 1.
fn viewer_founder() -> TreePeer {
    let k = DeviceKey::from_seed(&[1u8; 32]);
    let mut f = restricted_peer(1);
    f.add_trust(k.genesis());
    f.add_trust(k.set_access(AccessMode::LinkViewer, 1, [9u8; 16]));
    f.startup();
    f
}

/// A copy of `m` as it would arrive over the wire.
fn wire(m: &MeshMsg) -> MeshMsg {
    postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()
}

fn crash_after_redo_finish_before_cut_reconciliation() -> PathBuf {
    let (mut founder, df, _member, dm, mut revokee, dc) = restricted_board("finished-redo-new-cut");
    let path = "card.md";
    let removed = revokee.device_id().unwrap();
    for msg in save_text(&mut founder, &df, "hello world\n") { revokee.apply_and_persist(msg, &dc); }
    founder.text.faults.insert((path.into(), Barrier::Ready));
    for msg in save_text(&mut revokee, &dc, "world\n") {
        founder.authorize_and_apply(revokee.sign_mesh(msg).unwrap(), &df);
    }
    assert!(founder.text_busy(path));
    assert!(!founder.revoke_device(removed, &df).is_empty());
    founder.text.faults.insert((path.into(), Barrier::Finished));
    assert!(founder.retry_tick(&df, None).is_empty());
    let state = founder.load_recovery(&df).unwrap();
    assert!(state.text_intents().is_empty(), "the exact redo Finished before the crash");
    assert!(state.cuts()[&removed].cut.paths.is_empty(), "compensation was not yet planned");
    assert_eq!(std::fs::read_to_string(df.join(path)).unwrap(), "world\n");
    drop(founder);
    drop(revokee);
    for dir in [dm, dc] { std::fs::remove_dir_all(dir).unwrap(); }
    df
}

fn founder_records(d: &Path) -> PathBuf {
    auth_store::auth_path(d, &BOARD).parent().unwrap().to_path_buf()
}

fn state_hello() -> SyncMsg {
    SyncMsg::Hello { versions: vec![], lww_versions: vec![] }
}

fn save_text(peer: &mut TreePeer, dir: &Path, text: &str) -> Vec<SyncMsg> {
    std::fs::write(dir.join("card.md"), text).unwrap();
    peer.local_changes(&dir.join("card.md"), dir)
}

fn held_text_board(tag: &str, late: &str) -> (TreePeer, PathBuf, TreePeer, PathBuf, TreePeer, PathBuf, [u8; 32]) {
    let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board(tag);
    let removed = revokee.device_id().unwrap();
    for msg in save_text(&mut founder, &df, "hello world\n") {
        let signed = founder.sign_mesh(msg).unwrap();
        member.authorize_and_apply(wire(&signed), &dm);
        revokee.authorize_and_apply(signed, &dc);
    }
    for msg in save_text(&mut revokee, &dc, late) {
        member.authorize_and_apply(revokee.sign_mesh(msg).unwrap(), &dm);
    }
    assert_eq!(std::fs::read_to_string(dm.join("card.md")).unwrap(), late);
    for msg in founder.revoke_device(removed, &df) {
        member.authorize_and_apply(msg, &dm);
    }
    (founder, df, member, dm, revokee, dc, removed)
}

fn hello_round(founder: &mut TreePeer, df: &Path, member: &mut TreePeer, dm: &Path) {
    let hello = founder.sign_mesh(founder.hello()).unwrap();
    for msg in member.authorize_and_apply(hello, dm).swarm {
        for back in founder.authorize_and_apply(msg, df).swarm {
            member.authorize_and_apply(back, dm);
        }
    }
}

fn restart_founder(dir: &Path) -> TreePeer {
    let mut fresh = restricted_peer(1);
    fresh.set_board(BoardBinding::legacy(BOARD));
    fresh.restore_auth(dir);
    fresh.recover_auth(dir).unwrap();
    fresh.seed(dir);
    fresh
}

fn disk_text_record(dir: &Path) -> DurablePath {
    let Lookup::Found(record) = recovery::read_record(&record_path(&founder_records(dir), "card.md"), "card.md") else {
        panic!("expected a checked text record")
    };
    record
}

fn assert_text_record(dir: &Path, undo: &[riftpipe_core::sync::recovery::OpSpan]) -> String {
    let record = disk_text_record(dir);
    let DurableKind::Text { ops } = record.kind else { panic!("expected live text") };
    let mut doc = riftpipe_core::file_types::text::EgWalkerText::new("proof");
    assert!(doc.merge(&ops));
    assert!(doc.contains_op_spans(undo), "the record must retain the original undo IDs");
    let text = std::fs::read_to_string(dir.join("card.md")).unwrap();
    assert_eq!(doc.content(), text);
    text
}
