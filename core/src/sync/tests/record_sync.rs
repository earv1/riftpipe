//! Rows as documents: the record channel (`is_record_path`, `SyncMsg::Record`).

use std::collections::HashMap;

use crate::file_types::record::{self, Field};
use crate::sync::*;

const ROW: &str = "t/r1/row.toml";

fn row_bytes(s: &Syncer) -> Vec<u8> {
    record::materialize(&s.records[ROW])
}

#[test]
fn record_path_classification() {
    assert!(is_record_path("row.toml"));
    assert!(is_record_path("t/r1/row.toml"));
    assert!(!is_record_path("t/r1/row.toml.bak"));
    assert!(!is_record_path("t/xrow.toml"));
    assert!(!is_record_path("t/r1/row.md"));
    assert!(!is_record_path("t/r1/Row.TOML"), "exact case only");
    assert!(!is_record_path("t/r1/row.wal"));
    assert!(!is_record_path("t/r1/row.png"));
}

/// Every path lands in exactly one channel, in the documented order: `.wal`, `.png` (any
/// case), `row.toml`, `.md`, else LWW.
#[test]
fn path_classes_are_disjoint_in_order() {
    let class = |p: &str| {
        let hits = [is_wal_path(p), is_image_path(p), is_record_path(p), is_text_path(p)];
        assert!(hits.iter().filter(|h| **h).count() <= 1, "{p} is in more than one class: {hits:?}");
        ["wal", "image", "record", "text"].into_iter().zip(hits).find(|(_, h)| *h).map_or("lww", |(c, _)| c)
    };
    assert_eq!(class("log.wal"), "wal");
    assert_eq!(class("t/r1/row.wal"), "wal");
    assert_eq!(class("a/b.png"), "image");
    assert_eq!(class("A/B.PNG"), "image");
    assert_eq!(class("t/r1/row.png"), "image");
    assert_eq!(class("t/r1/row.toml"), "record");
    assert_eq!(class("row.toml"), "record");
    assert_eq!(class("t/r1/row.md"), "text");
    assert_eq!(class("board.md"), "text");
    assert_eq!(class("t/r1/meta.toml"), "lww");
    assert_eq!(class("t/r1/Row.TOML"), "lww");
    assert_eq!(class("a.jpg"), "lww");
}

#[test]
fn record_different_fields_both_survive() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    b.apply(a.local_lww(ROW, b"a = 1\nb = 1\n".to_vec(), 100));
    let ma = a.local_lww(ROW, b"a = 2\nb = 1\n".to_vec(), 200);
    let mb = b.local_lww(ROW, b"a = 1\nb = 2\n".to_vec(), 200);
    assert!(matches!(&ma, SyncMsg::Record { .. }));
    assert_eq!(a.apply(mb).0.unwrap().1, b"a = 2\nb = 2\n");
    assert_eq!(b.apply(ma).0.unwrap().1, b"a = 2\nb = 2\n");
    assert_eq!(row_bytes(&a), row_bytes(&b));
    assert_eq!(a.compare_hello(&b.hello()), Some(HelloCmp::default()));
    assert_eq!(b.compare_hello(&a.hello()), Some(HelloCmp::default()));
}

#[test]
fn record_same_field_later_wins_and_ties_converge() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let ma = a.local_lww(ROW, b"k = x\n".to_vec(), 200);
    let mb = b.local_lww(ROW, b"k = y\n".to_vec(), 300);
    a.apply(mb);
    b.apply(ma);
    assert_eq!(row_bytes(&a), b"k = y\n");
    assert_eq!(row_bytes(&b), b"k = y\n");

    // Equal versions: the value hash breaks the tie, the same way on both sides.
    let ma = a.local_lww(ROW, b"k = p\n".to_vec(), 1000);
    let mb = b.local_lww(ROW, b"k = q\n".to_vec(), 1000);
    a.apply(mb);
    b.apply(ma);
    assert_eq!(row_bytes(&a), row_bytes(&b));
    assert_eq!(a.compare_hello(&b.hello()), Some(HelloCmp::default()));
}

#[test]
fn record_unchanged_write_is_not_a_change() {
    let mut a = Syncer::new("a");
    a.local_lww(ROW, b"k = 1\n".to_vec(), 100);
    let g = a.generation();
    a.local_lww(ROW, b"k = 1\n".to_vec(), 200);
    a.local_lww(ROW, b"k=1\n# a comment\n".to_vec(), 300);
    assert_eq!(a.generation(), g, "same values (any formatting) change nothing");
}

#[test]
fn record_hello_ships_missing_and_differing_rows() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    a.local_lww(ROW, b"k = 1\n".to_vec(), 100);

    let (_, replies) = a.apply(SyncMsg::Hello { versions: vec![], lww_versions: vec![] });
    assert!(replies.iter().any(|m| matches!(m, SyncMsg::Record { path, .. } if path == ROW)));
    for m in replies {
        b.apply(m);
    }
    assert_eq!(row_bytes(&b), b"k = 1\n");

    let (_, replies) = a.apply(b.hello());
    assert!(replies.is_empty(), "an equal digest gets no reply");

    b.local_lww(ROW, b"k = 1\nm = 2\n".to_vec(), 200);
    assert_eq!(a.compare_hello(&b.hello()), Some(HelloCmp { we_ahead: true, they_ahead: true }));
    let (_, replies) = a.apply(b.hello());
    assert!(matches!(replies.as_slice(), [SyncMsg::Record { path, .. }] if path == ROW));
}

#[test]
fn record_ignores_lww_for_record_paths() {
    let mut a = Syncer::new("a");
    let (w, replies) = a.apply(SyncMsg::Lww { path: ROW.into(), version: 5, bytes: b"k = 1\n".to_vec() });
    assert!(w.is_none() && replies.is_empty());
    assert!(!a.records.contains_key(ROW));
    assert!(!a.lww.contains_key(ROW));
}

#[test]
fn record_merge_rejects_injected_lines() {
    let mut a = Syncer::new("a");
    a.apply(SyncMsg::Record {
        path: ROW.into(),
        fields: vec![
            ("a".into(), Field { value: Some("1\nb = 2".into()), version: 5 }),
            ("c".into(), Field { value: Some("3".into()), version: 5 }),
        ],
    });
    assert!(!a.records[ROW].contains_key("a"));
    assert!(!a.records[ROW].contains_key("b"));
    assert_eq!(row_bytes(&a), b"c = 3\n");
}

#[test]
fn record_for_a_non_record_path_is_ignored() {
    let mut a = Syncer::new("a");
    let (w, _) = a.apply(SyncMsg::Record {
        path: "t/r1/meta.toml".into(),
        fields: vec![("c".into(), Field { value: Some("3".into()), version: 5 })],
    });
    assert!(w.is_none());
    assert!(a.records.is_empty());
}

/// A wire round-trip copy (as a peer would receive it).
fn dup(m: &SyncMsg) -> SyncMsg {
    postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()
}

fn version_of(s: &Syncer, key: &str) -> u64 {
    s.records[ROW][key].version
}

#[test]
fn record_delete_applies_when_stale() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    b.receive(a.local_lww(ROW, b"k = 1\n".to_vec(), 100));
    let d = a.local_delete(ROW).expect("a row is deletable");
    assert!(matches!(&d, SyncMsg::Delete { origin: None, vv, version: 100, .. } if vv.is_empty()));
    let r = b.receive(d);
    assert_eq!(r.change, Some(Change::Remove { path: ROW.into() }));
    assert!(b.is_tombstoned(ROW));
    assert!(!b.records.contains_key(ROW));
    assert!(matches!(b.durable(ROW).map(|d| d.kind), Some(DurableKind::Deleted { .. })));
}

#[test]
fn record_edit_beats_concurrent_delete() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    b.receive(a.local_lww(ROW, b"j = 1\nk = 1\n".to_vec(), 100));
    let d = a.local_delete(ROW).unwrap();
    b.local_lww(ROW, b"j = 1\nk = 2\n".to_vec(), 200);

    let r = b.receive(d);
    assert!(r.change.is_none());
    assert!(matches!(r.replies.as_slice(), [SyncMsg::Record { path, .. }] if path == ROW));
    assert!(!b.is_tombstoned(ROW));

    let r = a.receive(r.replies.into_iter().next().unwrap());
    assert_eq!(r.change, Some(Change::Write { path: ROW.into(), bytes: b"j = 1\nk = 2\n".to_vec() }));
    assert!(!a.is_tombstoned(ROW));
    assert_eq!(row_bytes(&a), row_bytes(&b));
    assert!(a.compare_hello(&b.hello()).unwrap().consistent());
}

#[test]
fn record_recreate_after_delete_overrules_it() {
    let mut a = Syncer::new("a");
    a.local_lww(ROW, b"j = 1\nk = 1\n".to_vec(), 100);
    let d = a.local_delete(ROW).unwrap();
    a.local_lww(ROW, b"j = 2\n".to_vec(), 50); // a clock behind the deleted stamps
    assert!(a.records[ROW].values().all(|f| f.version > 100), "every field above the tombstone");
    assert!(matches!(a.durable(ROW).map(|d| d.kind), Some(DurableKind::RecordReborn { .. })));

    let r = a.receive(dup(&d));
    assert!(r.change.is_none());
    assert!(matches!(
        r.replies.as_slice(),
        [SyncMsg::Restore { path: p1, .. }, SyncMsg::Record { path: p2, .. }] if p1 == ROW && p2 == ROW
    ));
}

#[test]
fn record_durable_round_trip() {
    let mut a = Syncer::new("a");
    a.local_lww(ROW, b"a = 1\nb = 1\n".to_vec(), 100);
    let rec = a.durable(ROW).unwrap();
    assert!(matches!(rec.kind, DurableKind::Record { .. }));

    let mut x = Syncer::new("x");
    assert!(matches!(x.restore(rec.clone(), Some(b"b = 1\na=1\n"), 500), Restored::Clean));
    assert_eq!(x.records[ROW], a.records[ROW], "formatting differences keep the stamps");

    let mut y = Syncer::new("y");
    assert!(matches!(y.restore(rec.clone(), Some(b"a = 2\nb = 1\n"), 500), Restored::Changed(_)));
    assert_eq!(version_of(&y, "a"), 500, "the changed field is re-stamped");
    assert_eq!(version_of(&y, "b"), 100, "the unchanged field keeps its stamp");

    let mut z = Syncer::new("z");
    let Restored::Deleted(d) = z.restore(rec, None, 500) else { panic!("expected an offline delete") };
    assert!(z.is_tombstoned(ROW));
    let mut twin = Syncer::new("t");
    twin.local_lww(ROW, b"a = 1\nb = 1\n".to_vec(), 100);
    let live = twin.local_delete(ROW).unwrap();
    let ids = |m: &SyncMsg| match m {
        SyncMsg::Delete { ids, version, .. } => (ids.clone(), *version),
        _ => panic!("expected a Delete"),
    };
    assert_eq!(ids(&d), ids(&live), "an offline delete mints the live delete's id");
}

#[test]
fn record_restore_refuses_a_non_record_path() {
    let rec = DurablePath { path: "t/r1/meta.toml".into(), kind: DurableKind::Record { fields: vec![] }, disk: [0; 32] };
    assert!(matches!(Syncer::new("x").restore(rec, Some(b""), 1), Restored::Unusable));
    let lww = DurablePath { path: ROW.into(), kind: DurableKind::Lww { version: 5 }, disk: [0; 32] };
    assert!(matches!(Syncer::new("x").restore(lww, Some(b"k = 1\n"), 1), Restored::Unusable));
}

#[test]
fn hello_naming_a_tombstoned_row_gets_its_delete() {
    let mut a = Syncer::new("a");
    let mut c = Syncer::new("c");
    c.receive(a.local_lww(ROW, b"k = 1\n".to_vec(), 100));
    a.local_delete(ROW).unwrap();
    assert!(a.compare_hello(&c.hello()).unwrap().we_ahead);

    let r = a.receive(c.hello());
    assert!(r.replies.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == ROW)));
    for m in r.replies {
        c.receive(m);
    }
    assert!(c.is_tombstoned(ROW));
    assert!(a.compare_hello(&c.hello()).unwrap().consistent());
    assert!(c.compare_hello(&a.hello()).unwrap().consistent());
}

#[test]
fn record_never_revives_a_tombstoned_non_record_path() {
    let mut a = Syncer::new("a");
    a.local_lww("t/m.toml", b"v".to_vec(), 100);
    a.local_delete("t/m.toml").unwrap();
    let r = a.receive(SyncMsg::Record {
        path: "t/m.toml".into(),
        fields: vec![("k".into(), Field { value: Some("1".into()), version: 9_999 })],
    });
    assert!(r.change.is_none() && r.save.is_none());
    assert!(a.is_tombstoned("t/m.toml"));
    assert!(a.records.is_empty());
}

#[test]
fn record_stale_copy_after_delete_is_answered_with_the_delete() {
    let mut a = Syncer::new("a");
    let stale = a.local_lww(ROW, b"k = 1\n".to_vec(), 100);
    a.local_delete(ROW).unwrap();
    let r = a.receive(stale);
    assert!(r.change.is_none());
    assert!(matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]));
    assert!(a.is_tombstoned(ROW));
    assert!(a.full_state().iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == ROW)));
}

#[test]
fn catchup_sends_lww_and_records_before_text_deltas_sorted() {
    let mut a = Syncer::new("a");
    a.local_text("tickets/tk_2/card.md", "# Two\n");
    a.local_text("tickets/tk_1/card.md", "# One\n");
    a.local_text("board.md", "# Board\n\n- Backlog\n- Done\n");
    a.local_lww("tickets/tk_2/row.toml", b"column = \"Backlog\"\ndone = false\nposition = 1\n".to_vec(), 200);
    a.local_lww("tickets/tk_1/row.toml", b"column = \"Backlog\"\ndone = false\nposition = 0\n".to_vec(), 100);
    a.local_lww("z.toml", b"v = 2\n".to_vec(), 200);
    a.local_lww("a.toml", b"v = 1\n".to_vec(), 100);

    let check_order = |label: &str, msgs: &[SyncMsg]| {
        let first_text = msgs
            .iter()
            .position(|m| matches!(m, SyncMsg::TextDelta { .. }))
            .expect("at least one TextDelta");
        let last_meta = msgs
            .iter()
            .rposition(|m| matches!(m, SyncMsg::Lww { .. } | SyncMsg::Record { .. }))
            .expect("at least one Lww or Record");
        assert!(
            last_meta < first_text,
            "{label}: every Lww and Record must precede every TextDelta (last_meta={last_meta}, first_text={first_text})"
        );
        let lww_paths: Vec<&str> = msgs
            .iter()
            .filter_map(|m| match m {
                SyncMsg::Lww { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(lww_paths, vec!["a.toml", "z.toml"], "{label}: Lww paths sorted");
        let record_paths: Vec<&str> = msgs
            .iter()
            .filter_map(|m| match m {
                SyncMsg::Record { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            record_paths,
            vec!["tickets/tk_1/row.toml", "tickets/tk_2/row.toml"],
            "{label}: Record paths sorted"
        );
        let text_paths: Vec<&str> = msgs
            .iter()
            .filter_map(|m| match m {
                SyncMsg::TextDelta { path, .. } => Some(path.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            text_paths,
            vec!["board.md", "tickets/tk_1/card.md", "tickets/tk_2/card.md"],
            "{label}: TextDelta paths sorted (board.md first)"
        );
    };

    let hello_replies = a.receive(Syncer::new("b").hello()).replies;
    check_order("Hello reply", &hello_replies);

    let full = a.full_state();
    check_order("full_state", &full);

    // Fresh receiver converges cleanly when Lww and Record arrive before TextDelta:
    // no replies, no resyncs, no parked paths, matching bytes and consistent Hellos.
    for (name, msgs) in [("hello_receiver", hello_replies), ("full_state_receiver", full)] {
        let mut rx = Syncer::new(name);
        let mut written: HashMap<String, Vec<u8>> = HashMap::new();
        for m in msgs {
            let applied = rx.receive(m);
            assert!(applied.replies.is_empty(), "{name}: unexpected reply on catch-up");
            assert!(rx.parked_paths().is_empty(), "{name}: unexpected parked path");
            if let Some(Change::Write { path, bytes }) = applied.change {
                written.insert(path, bytes);
            }
        }
        assert_eq!(written.get("a.toml").map(Vec::as_slice), Some(&b"v = 1\n"[..]));
        assert_eq!(written.get("z.toml").map(Vec::as_slice), Some(&b"v = 2\n"[..]));
        assert_eq!(
            written.get("tickets/tk_1/row.toml").map(Vec::as_slice),
            Some(&b"column = \"Backlog\"\ndone = false\nposition = 0\n"[..])
        );
        assert_eq!(
            written.get("tickets/tk_2/row.toml").map(Vec::as_slice),
            Some(&b"column = \"Backlog\"\ndone = false\nposition = 1\n"[..])
        );
        assert_eq!(written.get("board.md").map(Vec::as_slice), Some(&b"# Board\n\n- Backlog\n- Done\n"[..]));
        assert_eq!(written.get("tickets/tk_1/card.md").map(Vec::as_slice), Some(&b"# One\n"[..]));
        assert_eq!(written.get("tickets/tk_2/card.md").map(Vec::as_slice), Some(&b"# Two\n"[..]));
        assert!(a.compare_hello(&rx.hello()).unwrap().consistent(), "{name}: a vs rx consistent");
        assert!(rx.compare_hello(&a.hello()).unwrap().consistent(), "{name}: rx vs a consistent");
    }
}
