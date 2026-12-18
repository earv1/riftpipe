use crate::sync::*;

fn big_sync_msg() -> MeshMsg {
    // ~20 KiB of low-compressibility payload rides an Lww so the encoded
    // frame decisively exceeds one chunk.
    let mut bytes = Vec::with_capacity(20_000);
    let mut x: u32 = 0x1234_5678;
    for _ in 0..20_000 {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        bytes.push((x >> 24) as u8);
    }
    MeshMsg::Sync(SyncMsg::Lww { path: "big.bin".into(), version: 9, bytes })
}

#[test]
fn small_messages_stay_plain_frames() {
    let msg = MeshMsg::Sync(SyncMsg::Resync { path: "p".into() });
    let frames = encode_mesh_frames(&msg);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0], postcard::to_allocvec(&msg).unwrap(), "byte-identical to plain");
    assert!(matches!(
        MeshAssembler::new().feed(&frames[0]),
        Some(MeshMsg::Sync(SyncMsg::Resync { .. }))
    ));
}

#[test]
fn big_message_chunks_under_the_limit_and_reassembles() {
    let msg = big_sync_msg();
    let frames = encode_mesh_frames(&msg);
    assert!(frames.len() > 1, "a 20 KiB message must chunk");
    for f in &frames {
        assert!(f.len() <= 4096, "every frame under iroh-gossip's default: {}", f.len());
    }
    let mut asm = MeshAssembler::new();
    let mut out = None;
    for f in &frames {
        let got = asm.feed(f);
        assert!(out.is_none() || got.is_none(), "completes exactly once");
        out = out.or(got);
    }
    match out.expect("reassembled") {
        MeshMsg::Sync(SyncMsg::Lww { path, version, bytes }) => {
            assert_eq!((path.as_str(), version, bytes.len()), ("big.bin", 9, 20_000));
        }
        _ => panic!("wrong message out"),
    }
}

#[test]
fn out_of_order_and_interleaved_senders_reassemble() {
    let a = big_sync_msg();
    let b = MeshMsg::Sync(SyncMsg::Lww {
        path: "other.bin".into(),
        version: 1,
        bytes: vec![0xAB; 10_000],
    });
    let (mut fa, fb) = (encode_mesh_frames(&a), encode_mesh_frames(&b));
    fa.reverse(); // out of order
    let mut asm = MeshAssembler::new();
    let mut done = 0;
    // Interleave the two chunk streams.
    let mut it_a = fa.iter();
    let mut it_b = fb.iter();
    loop {
        let (na, nb) = (it_a.next(), it_b.next());
        for f in [na, nb].into_iter().flatten() {
            if asm.feed(f).is_some() {
                done += 1;
            }
        }
        if na.is_none() && nb.is_none() {
            break;
        }
    }
    assert_eq!(done, 2, "both interleaved messages reassemble");
}

#[test]
fn duplicate_chunks_and_rebroadcasts_are_idempotent() {
    let frames = encode_mesh_frames(&big_sync_msg());
    let mut asm = MeshAssembler::new();
    // Feed the first chunk twice, then the rest — still completes once.
    assert!(asm.feed(&frames[0]).is_none());
    assert!(asm.feed(&frames[0]).is_none());
    let mut out = 0;
    for f in &frames[1..] {
        if asm.feed(f).is_some() {
            out += 1;
        }
    }
    assert_eq!(out, 1);
    // A full re-broadcast (same content hash id) reassembles again fine.
    let mut again = 0;
    for f in &frames {
        if asm.feed(f).is_some() {
            again += 1;
        }
    }
    assert_eq!(again, 1, "re-broadcast reuses the id and still completes");
}

#[test]
fn bogus_headers_and_junk_are_dropped() {
    let mut asm = MeshAssembler::new();
    assert!(asm.feed(b"\xff\xff\xff").is_none(), "junk frame");
    let zero = MeshMsg::Chunk { id: 1, index: 0, total: 0, bytes: vec![] };
    assert!(asm.feed(&postcard::to_allocvec(&zero).unwrap()).is_none(), "total=0");
    let huge = MeshMsg::Chunk { id: 2, index: 0, total: u32::MAX, bytes: vec![1] };
    assert!(asm.feed(&postcard::to_allocvec(&huge).unwrap()).is_none(), "total cap");
    let oob = MeshMsg::Chunk { id: 3, index: 5, total: 2, bytes: vec![1] };
    assert!(asm.feed(&postcard::to_allocvec(&oob).unwrap()).is_none(), "index >= total");
}

#[test]
fn eviction_is_counted() {
    fn payload(i: usize) -> MeshMsg {
        let mut bytes = vec![0u8; 10_000];
        let mut x: u32 = 0x1234_5678 ^ i as u32;
        for b in &mut bytes {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *b = (x >> 24) as u8;
        }
        MeshMsg::Sync(SyncMsg::Lww { path: format!("f{i}.bin"), version: 1, bytes })
    }

    let messages: Vec<Vec<Vec<u8>>> = (0..65).map(|i| encode_mesh_frames(&payload(i))).collect();
    for frames in &messages {
        assert!(frames.len() > 1, "a 10 KB payload must chunk");
    }

    let mut asm = MeshAssembler::new();
    for frames in &messages {
        asm.feed(&frames[0]);
    }
    assert_eq!(asm.evictions(), 1);

    // Message #1 kept its slot — its remaining frames complete it. Checked
    // FIRST: completing it removes its slot from tracking, so it can't be
    // knocked out by the eviction that re-touching #0 below triggers.
    let mut completed1 = false;
    for f in &messages[1][1..] {
        if asm.feed(f).is_some() {
            completed1 = true;
        }
    }
    assert!(completed1, "message #1 still had its slot and completes");

    // Message #0's slot was evicted — its remaining frames can't complete it.
    let mut completed0 = false;
    for f in &messages[0][1..] {
        if asm.feed(f).is_some() {
            completed0 = true;
        }
    }
    assert!(!completed0, "an evicted message cannot be completed by its remaining frames");
}
