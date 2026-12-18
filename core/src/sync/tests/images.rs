use std::collections::HashMap;

use crate::file_types::binary::image::{ImageSv, TileImage};
use crate::sync::tombstone::TOMB_PENDING_ROUNDS;
use crate::sync::*;

use super::dup;

// -- Images (v7): `.png` paths as tile images on the strategy channel -------------------------

const IMG: &str = "att/pic.png";
const RED: [u8; 4] = [255, 0, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

/// A 128×128 white PNG, with `tiles` (tile coords) filled in their colours.
fn png_with(tiles: &[((u32, u32), [u8; 4])]) -> Vec<u8> {
    let (w, h) = (128u32, 128u32);
    let mut px = WHITE.repeat((w * h) as usize);
    for &((tx, ty), c) in tiles {
        for y in ty * 64..(ty + 1) * 64 {
            for x in tx * 64..(tx + 1) * 64 {
                let i = ((y * w + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&c);
            }
        }
    }
    crate::file_types::binary::image::encode_rgba(w, h, &px)
}

fn pixel(png: &[u8], x: u32, y: u32) -> [u8; 4] {
    let img = crate::file_types::binary::image::decode_rgba(png).expect("a decodable PNG");
    let i = ((y * img.w + x) * 4) as usize;
    [img.px[i], img.px[i + 1], img.px[i + 2], img.px[i + 3]]
}

/// Deliver `to_a` / `to_b` via `receive`, forwarding replies until quiet. Returns the last
/// `Change::Write` per path on each side.
fn pump(
    a: &mut Syncer,
    b: &mut Syncer,
    mut to_a: Vec<SyncMsg>,
    mut to_b: Vec<SyncMsg>,
) -> (HashMap<String, Vec<u8>>, HashMap<String, Vec<u8>>) {
    let (mut got_a, mut got_b) = (HashMap::new(), HashMap::new());
    for round in 0.. {
        if to_a.is_empty() && to_b.is_empty() {
            break;
        }
        assert!(round < 32, "pump did not settle");
        let (mut next_a, mut next_b) = (Vec::new(), Vec::new());
        for m in to_a.drain(..) {
            let r = a.receive(m);
            if let Some(Change::Write { path, bytes }) = r.change {
                got_a.insert(path, bytes);
            }
            next_b.extend(r.replies);
        }
        for m in to_b.drain(..) {
            let r = b.receive(m);
            if let Some(Change::Write { path, bytes }) = r.change {
                got_b.insert(path, bytes);
            }
            next_a.extend(r.replies);
        }
        to_a = next_a;
        to_b = next_b;
    }
    (got_a, got_b)
}

/// Two peers holding the same base image.
fn image_pair() -> (Syncer, Syncer) {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let m = a.local_image(IMG, &png_with(&[])).expect("a new image ships");
    let (_, got_b) = pump(&mut a, &mut b, vec![], vec![m]);
    assert_eq!(pixel(&got_b[IMG], 10, 10), WHITE);
    (a, b)
}

#[test]
fn image_edits_to_different_tiles_both_survive() {
    let (mut a, mut b) = image_pair();
    let ma = a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
    let mb = b.local_image(IMG, &png_with(&[((1, 1), BLUE)])).unwrap();
    let (got_a, got_b) = pump(&mut a, &mut b, vec![mb], vec![ma]);
    for got in [&got_a[IMG], &got_b[IMG]] {
        assert_eq!(pixel(got, 10, 10), RED);
        assert_eq!(pixel(got, 70, 70), BLUE);
    }
    assert_eq!(a.durable(IMG).unwrap().disk, b.durable(IMG).unwrap().disk);
    assert!(matches!(a.durable(IMG).unwrap().kind, DurableKind::Image { .. }));
}

#[test]
fn image_same_tile_conflict_is_lww() {
    let (mut a, mut b) = image_pair();
    let ma = a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
    let mb = b.local_image(IMG, &png_with(&[((0, 0), BLUE)])).unwrap();
    pump(&mut a, &mut b, vec![mb], vec![ma]);
    let (da, db) = (a.durable(IMG).unwrap().disk, b.durable(IMG).unwrap().disk);
    assert_eq!(da, db, "same-tile conflict converges");
    // B edits again: its version is past both, so it wins everywhere.
    let mb = b.local_image(IMG, &png_with(&[((0, 0), GREEN)])).unwrap();
    let (got_a, _) = pump(&mut a, &mut b, vec![mb], vec![]);
    assert_eq!(pixel(&got_a[IMG], 10, 10), GREEN);
}

#[test]
fn image_hello_digest_repairs_a_dropped_delta() {
    let (mut a, mut b) = image_pair();
    let _dropped = a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
    let replies = a.receive(b.hello()).replies;
    assert!(
        replies.iter().any(|m| matches!(m, SyncMsg::StratAdvert { path, reply: true, .. } if path == IMG)),
        "a Hello is answered with a digest per held image"
    );
    let (_, got_b) = pump(&mut a, &mut b, vec![], replies);
    assert_eq!(pixel(&got_b[IMG], 10, 10), RED);
    assert_eq!(a.durable(IMG).unwrap().disk, b.durable(IMG).unwrap().disk);
}

#[test]
fn image_full_state_catches_up_a_fresh_peer() {
    let mut a = Syncer::new("a");
    a.local_text("card.md", "hi\n");
    a.local_image(IMG, &png_with(&[((1, 0), BLUE)])).unwrap();
    let mut c = Syncer::new("c");
    let full = a.full_state();
    let (_, got_c) = pump(&mut a, &mut c, vec![], full);
    assert_eq!(pixel(&got_c[IMG], 70, 10), BLUE);
    assert_eq!(a.durable(IMG).unwrap().disk, c.durable(IMG).unwrap().disk);
}

#[test]
fn image_delete_reaches_a_holder_and_concurrent_edit_wins() {
    // A plain delete removes B's identical copy.
    let (mut a, mut b) = image_pair();
    let del = a.local_delete(IMG).expect("a held image deletes");
    let r = b.receive(del);
    assert_eq!(r.change, Some(Change::Remove { path: IMG.into() }));
    assert!(b.is_tombstoned(IMG) && b.durable(IMG).is_some());

    // A delete racing B's edit: B's edit wins, and A revives it.
    let (mut a, mut b) = image_pair();
    let del = a.local_delete(IMG).unwrap();
    let mb = b.local_image(IMG, &png_with(&[((1, 1), BLUE)])).unwrap();
    let (got_a, _) = pump(&mut a, &mut b, vec![mb], vec![del]);
    assert!(!a.is_tombstoned(IMG) && !b.is_tombstoned(IMG));
    assert_eq!(pixel(&got_a[IMG], 70, 70), BLUE);
    assert_eq!(a.durable(IMG).unwrap().disk, b.durable(IMG).unwrap().disk);
}

#[test]
fn image_stale_holder_is_deleted_after_one_extra_round() {
    let (mut a, mut b) = image_pair();
    let _missed = a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
    let del = a.local_delete(IMG).unwrap();
    // B holds the base A had moved past: it can't prove it's stale, so it answers with its
    // state; A finds it dominated by the deleted image, learns its fingerprint, re-asserts.
    let r = b.receive(del);
    assert!(r.change.is_none());
    let (got_a, got_b) = pump(&mut a, &mut b, r.replies, vec![]);
    assert!(got_a.is_empty() && got_b.is_empty(), "nothing is revived");
    assert!(a.is_tombstoned(IMG) && b.is_tombstoned(IMG), "B deleted after the extra round");

    // Now A's edit push, delayed (a lazy-edge repair, a relay), finally reaches B. B kept
    // the base; base + that tile is exactly what A deleted: B stays deleted, writes nothing.
    let r = b.receive(dup(&_missed));
    assert!(r.change.is_none(), "a late patch the deleter had seen never revives");
    assert!(b.is_tombstoned(IMG));
    assert!(r.replies.iter().all(|m| matches!(m, SyncMsg::Delete { .. })));
}

/// The deleter edited again after the push that arrives late: base + that tile isn't what
/// it deleted, but nothing in the late patch is past the delete's version — still stale.
#[test]
fn image_late_patch_older_than_the_delete_never_revives() {
    let (mut a, mut b) = image_pair();
    let late = a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
    a.local_image(IMG, &png_with(&[((0, 0), RED), ((1, 0), GREEN)])).unwrap();
    let del = a.local_delete(IMG).unwrap();
    let r = b.receive(del);
    pump(&mut a, &mut b, r.replies, vec![]);
    assert!(b.is_tombstoned(IMG));
    let r = b.receive(late);
    assert!(r.change.is_none() && b.is_tombstoned(IMG));
}

/// A noise image of `w × h` (incompressible, so its tiles span several ~1 MiB patches).
fn noise_png(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut x = seed;
    let mut px = vec![0u8; (w * h * 4) as usize];
    for b in px.iter_mut() {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *b = x as u8;
    }
    crate::file_types::binary::image::encode_rgba(w, h, &px)
}

/// A peer grows the image to a size whose push spans several patches; only the first has
/// arrived. Re-observing (or restoring from) the old-size file must not stamp the cells
/// still missing as fresh transparent tiles — that would erase the grow everywhere. A
/// fresh peer holding only that piece (never written to disk) isn't an offline delete.
#[test]
fn image_incomplete_grow_is_never_overwritten_by_holes() {
    let (mut a, mut b) = image_pair();
    let grow = b.local_image_outcome(IMG, &noise_png(1024, 1024, 7)).msgs;
    assert!(grow.len() >= 3, "{} patches", grow.len());
    let r = a.receive(dup(&grow[0]));
    assert!(r.change.is_none(), "an incomplete picture isn't written");
    let out = a.local_image_outcome(IMG, &png_with(&[]));
    assert!(out.msgs.is_empty(), "no tiles pushed: {} messages", out.msgs.len());
    assert!(out.write_back.is_none(), "no picture with holes is written back");

    let rec = a.durable(IMG).unwrap();
    let mut restarted = Syncer::new("a2");
    assert!(matches!(restarted.restore(rec, Some(&png_with(&[])), 0), Restored::Clean));
    assert!(restarted.local_image_outcome(IMG, &png_with(&[])).msgs.is_empty());

    let mut fresh = Syncer::new("c");
    fresh.receive(dup(&grow[0]));
    let rec = fresh.durable(IMG).unwrap();
    let mut back = Syncer::new("c2");
    assert!(matches!(back.restore(rec, None, 0), Restored::Clean), "not an offline delete");
    assert!(!back.is_tombstoned(IMG));
    // The rest arrives: the whole grow lands, once.
    let mut writes = 0;
    for m in &grow[1..] {
        if matches!(a.receive(dup(m)).change, Some(Change::Write { .. })) {
            writes += 1;
        }
    }
    assert_eq!(writes, 1);
    assert_eq!(a.durable(IMG).unwrap().disk, b.durable(IMG).unwrap().disk);
}

/// A hostile `Delete` version is capped, so a later re-creation's clock can't overflow.
#[test]
fn image_remote_delete_version_is_capped() {
    let (_, mut b) = image_pair();
    b.receive(SyncMsg::Delete {
        path: IMG.into(),
        ids: vec![1],
        seen: vec![b.images[IMG].fingerprint()],
        origin: None,
        vv: vec![],
        version: u64::MAX,
    });
    assert!(b.is_tombstoned(IMG));
    assert_eq!(b.tombs[IMG].t.version, crate::file_types::binary::image::MAX_VERSION);
}

/// Patches for a tombstone that never complete (an incomplete holder) are dropped after a
/// few Hello rounds instead of being kept forever.
#[test]
fn image_tombstone_drops_pending_pieces_after_a_few_rounds() {
    let (mut a, mut b) = image_pair();
    let del = a.local_delete(IMG).unwrap();
    let mut c = Syncer::new("c");
    c.receive(del);
    let piece = b.local_image(IMG, &png_with(&[((1, 1), BLUE)])).unwrap();
    assert!(c.receive(piece).change.is_none());
    assert!(c.tombs[IMG].pending.is_some(), "kept while it may complete");
    for _ in 0..=TOMB_PENDING_ROUNDS {
        c.receive(Syncer::new("x").hello());
    }
    assert!(c.tombs[IMG].pending.is_none(), "dropped after the rounds");
}

#[test]
fn image_record_restores_clean_changed_and_deleted() {
    let mut a = Syncer::new("a");
    let base = png_with(&[((0, 0), RED)]);
    a.local_image(IMG, &base).unwrap();
    let rec = a.durable(IMG).unwrap();

    let mut clean = Syncer::new("r1");
    assert!(matches!(clean.restore(rec.clone(), Some(&base), 0), Restored::Clean));
    assert_eq!(clean.durable(IMG).unwrap().disk, rec.disk);

    let mut changed = Syncer::new("r2");
    let edited = png_with(&[((0, 0), RED), ((1, 1), BLUE)]);
    let Restored::Changed(SyncMsg::StratDelta { path, .. }) = changed.restore(rec.clone(), Some(&edited), 0) else {
        panic!("an offline edit is a local change")
    };
    assert_eq!(path, IMG);

    let mut deleted = Syncer::new("r3");
    assert!(matches!(deleted.restore(rec, None, 0), Restored::Deleted(SyncMsg::Delete { .. })));
    let tomb_rec = deleted.durable(IMG).unwrap();
    let DurableKind::Deleted { ops, .. } = &tomb_rec.kind else { panic!("a Deleted record") };
    assert!(!ops.is_empty(), "the deleted image is kept");
    let mut again = Syncer::new("r4");
    assert!(matches!(again.restore(tomb_rec, None, 0), Restored::Clean));
    assert!(again.is_tombstoned(IMG));
}

#[test]
fn image_recreation_overrules_the_old_delete() {
    let (mut a, mut b) = image_pair();
    let del = a.local_delete(IMG).unwrap();
    let old = dup(&del);
    b.receive(del);
    assert!(b.is_tombstoned(IMG));
    let m = a.local_image(IMG, &png_with(&[((1, 0), GREEN)])).expect("re-creation ships");
    assert!(!a.is_tombstoned(IMG));
    // B replays the old Delete: A answers Restore plus its full state.
    let r = a.receive(old);
    assert!(r.change.is_none());
    assert!(matches!(&r.replies[0], SyncMsg::Restore { path, .. } if path == IMG));
    assert!(matches!(&r.replies[1], SyncMsg::StratDelta { path, .. } if path == IMG));
    let (_, got_b) = pump(&mut a, &mut b, vec![], vec![m]);
    assert!(!b.is_tombstoned(IMG));
    assert_eq!(pixel(&got_b[IMG], 70, 10), GREEN);
}

#[test]
fn image_paths_ignore_v6_lww_and_hello_inventory() {
    let mut s = Syncer::new("a");
    let r = s.receive(SyncMsg::Lww { path: "x.png".into(), version: 99, bytes: png_with(&[]) });
    assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none());
    assert!(s.durable("x.png").is_none());
    let hello = SyncMsg::Hello { versions: vec![], lww_versions: vec![("x.png".into(), 99)] };
    assert!(s.compare_hello(&hello).unwrap().consistent());
    assert!(is_image_path("A/B.PNG") && !is_image_path("a.png.md") && !is_image_path("a.jpg"));
}

#[test]
fn local_image_ignores_undecodable_bytes() {
    let mut s = Syncer::new("a");
    let g = s.generation();
    assert!(s.local_image(IMG, b"not a png").is_none());
    assert!(s.local_image(IMG, b"").is_none());
    assert!(s.durable(IMG).is_none());
    assert_eq!(s.generation(), g);
    assert!(s.local_image(".hidden/x.png", &png_with(&[])).is_none());
}

/// A peer that tombstoned an image it never held judges a late copy by version: the
/// create patch arriving after the delete (versions ≤ the deleter's clock) stays deleted.
#[test]
fn image_never_held_tombstone_rejects_a_late_old_copy() {
    let mut a = Syncer::new("a");
    let create = a.local_image(IMG, &png_with(&[])).unwrap();
    a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
    let del = a.local_delete(IMG).unwrap();
    let mut c = Syncer::new("c");
    assert!(c.receive(del).change.is_none());
    assert!(c.is_tombstoned(IMG));
    let r = c.receive(create);
    assert!(r.change.is_none(), "the old copy is not revived");
    assert!(c.is_tombstoned(IMG));
    assert!(matches!(&r.replies[..], [SyncMsg::Delete { .. }]), "its holder is told again");
}

/// A tombstone never revives into a picture with holes: a new but partial patch waits
/// for the rest; a revival from the deleter (re-stamped past the delete) is accepted by a
/// peer that never held the image.
#[test]
fn image_tombstone_revives_only_a_complete_image() {
    // A and B hold the base; A deletes while B edits one tile (a one-tile push).
    let (mut a, mut b) = image_pair();
    let del = a.local_delete(IMG).unwrap();
    let mut c = Syncer::new("c");
    c.receive(dup(&del));
    let push = b.local_image(IMG, &png_with(&[((1, 1), BLUE)])).unwrap();
    // C never held the image: one tile can't make a picture.
    let r = c.receive(dup(&push));
    assert!(r.change.is_none() && c.is_tombstoned(IMG));
    // A kept the deleted image: base + B's tile is complete — B's concurrent edit wins.
    let r = a.receive(push);
    assert!(matches!(r.change, Some(Change::Write { .. })));
    assert!(!a.is_tombstoned(IMG));
    // A's revival is a fresh write: C (judging by version alone) takes it.
    let (_, got_c) = pump(&mut a, &mut c, vec![], r.replies);
    assert!(!c.is_tombstoned(IMG));
    assert_eq!(pixel(&got_c[IMG], 70, 70), BLUE);
    assert_eq!(a.durable(IMG).unwrap().disk, c.durable(IMG).unwrap().disk);
    let _ = b.receive(del);
}

/// A big image's catch-up is several ~1 MiB patches (under the mesh's per-message
/// limit), and a fresh peer writes the file once, when the picture is complete.
#[test]
fn image_full_state_is_chunked_and_written_once_complete() {
    let mut x: u32 = 0x1234_5678;
    let mut px = vec![0u8; 1024 * 1024 * 4];
    for b in px.iter_mut() {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *b = x as u8;
    }
    let big = crate::file_types::binary::image::encode_rgba(1024, 1024, &px);
    let mut a = Syncer::new("a");
    let out = a.local_image_outcome(IMG, &big);
    assert!(out.msgs.len() >= 4, "the first push is chunked too: {}", out.msgs.len());
    let full: Vec<SyncMsg> = a.full_state().into_iter().filter(|m| matches!(m, SyncMsg::StratDelta { .. })).collect();
    assert!(full.len() >= 4);
    let mut c = Syncer::new("c");
    let mut writes = 0;
    for m in full {
        assert!(postcard::to_allocvec(&m).unwrap().len() < 2 << 20);
        if matches!(c.receive(m).change, Some(Change::Write { .. })) {
            writes += 1;
        }
    }
    assert_eq!(writes, 1, "one write, once complete");
    assert_eq!(a.durable(IMG).unwrap().disk, c.durable(IMG).unwrap().disk);
}

/// Re-saving a stale copy (taken before a peer's merged edit) doesn't revert the merged
/// tile: nothing is sent for it, and the driver gets the merged bytes to write back.
#[test]
fn image_stale_resave_keeps_the_merged_tile_and_writes_it_back() {
    let (mut a, mut b) = image_pair();
    let red = b.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
    a.receive(red);
    let out = a.local_image_outcome(IMG, &png_with(&[]));
    assert!(out.msgs.is_empty(), "nothing to send");
    let back = out.write_back.expect("the merged image goes back to disk");
    assert_eq!(pixel(&back, 10, 10), RED);
    let out = a.local_image_outcome(IMG, b"junk");
    assert!(out.undecodable && out.msgs.is_empty() && out.write_back.is_none());
}

/// A swarm-wide Hello draws one digest per holder; a peer that differs answers ONE of
/// them, with a grid addressed to that holder, and only that holder sends the tiles.
#[test]
fn image_digest_answers_are_addressed_and_deduped() {
    let (mut a, mut b) = image_pair();
    let mut c = Syncer::new("c");
    let full = a.full_state();
    pump(&mut a, &mut c, vec![], full);
    let mut x = Syncer::new("x"); // holds nothing
    let hello = x.hello();
    let from_a = a.receive(dup(&hello)).replies;
    let from_b = b.receive(dup(&hello)).replies;
    x.receive(dup(&hello)); // a new round
    let mut asks = Vec::new();
    for m in from_a.iter().chain(&from_b) {
        asks.extend(x.receive(dup(m)).replies);
    }
    assert_eq!(asks.len(), 1, "one answer for two identical digests: {}", asks.len());
    let SyncMsg::StratAdvert { sv, .. } = &asks[0] else { panic!("a grid") };
    let Some(ImageSv::GridTo { to, from, .. }) = TileImage::parse_sv(sv) else { panic!("addressed") };
    assert_eq!((to.as_str(), from.as_str()), ("a", "x"));
    // Only the addressee answers.
    assert!(b.receive(dup(&asks[0])).replies.is_empty());
    assert!(c.receive(dup(&asks[0])).replies.is_empty());
    let (got_x, _) = pump(&mut x, &mut a, vec![], vec![dup(&asks[0])]);
    let _ = got_x;
    assert_eq!(a.durable(IMG).unwrap().disk, x.durable(IMG).unwrap().disk);
}

/// An image holder answers a re-asserted `Delete` (sent by every tombstoned peer) with its
/// state once per round, not once per sender.
#[test]
fn image_holder_answers_a_repeated_delete_once_per_round() {
    let (mut a, mut b) = image_pair();
    let del = a.local_delete(IMG).unwrap();
    b.local_image(IMG, &png_with(&[((1, 1), BLUE)])).unwrap();
    assert!(!b.receive(dup(&del)).replies.is_empty(), "the concurrent edit answers");
    assert!(b.receive(dup(&del)).replies.is_empty(), "the same delete again: no second answer");
    b.receive(a.hello());
    assert!(!b.receive(del).replies.is_empty(), "a new round re-arms it");
}
