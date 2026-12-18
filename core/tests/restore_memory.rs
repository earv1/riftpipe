//! What a restarted peer holds in memory after restoring a board's durable records
//! (riftpipe tk_787d862a): bounded by the records' size, not by the images' raw pixels.
//! Its own test binary, so its counting allocator sees only this test.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use riftpipe_core::file_types::binary::image::{encode_rgba, Rgba, TileImage};
use riftpipe_core::sync::{DurableKind, DurablePath, Restored, Syncer, TreeTombstone};

/// The system allocator, counting the bytes currently allocated.
struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        System.dealloc(ptr, layout)
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(new_size, Relaxed);
        LIVE.fetch_sub(layout.size(), Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// A screenshot-like `w × h` image: a flat page with blocks of dark "text" runs, so its tiles
/// compress the way real screenshots' do (a few hundred bytes of PNG per 16 KiB tile).
fn screenshot(w: u32, h: u32, seed: u32) -> Rgba {
    let mut px = vec![0xF4u8; (w * h * 4) as usize];
    let mut x = seed.wrapping_mul(0x9E37_79B9) | 1;
    for y in (16..h - 16).step_by(18) {
        let mut col = 24;
        while col < w - 64 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let len = 8 + x % 48;
            for yy in y..y + 10 {
                for xx in col..(col + len).min(w) {
                    let i = ((yy * w + xx) * 4) as usize;
                    px[i..i + 3].copy_from_slice(&[0x20, 0x20 + (seed % 64) as u8, 0x30]);
                }
            }
            col += len + 6 + x % 10;
        }
    }
    Rgba { w, h, px }
}

/// The durable record of image `i` at `path`: live (`Image`), or deleted with its tile state kept
/// in the tombstone (`Deleted`), as a peer that held the image and then deleted it writes it.
fn image_record(path: &str, i: u32, deleted: bool) -> (DurablePath, Vec<u8>) {
    let shot = screenshot(512, 320, i);
    let png = encode_rgba(shot.w, shot.h, &shot.px);
    let mut img = TileImage::new();
    assert!(img.observe(&png));
    let state = img.encode_state();
    let kind = if deleted {
        let tomb = TreeTombstone {
            ids: vec![u64::from(i) + 1],
            seen: vec![img.fingerprint()],
            origin: None,
            vv: Vec::new(),
            version: img.max_version(),
            prior: Vec::new(),
        };
        DurableKind::Deleted { tomb, ops: state, past: Vec::new() }
    } else {
        DurableKind::Image { state, superseded: Vec::new() }
    };
    let disk = *blake3::hash(&img.materialize()).as_bytes();
    (DurablePath { path: path.to_string(), kind, disk }, png)
}

/// Restoring N live and N deleted screenshots keeps about their record size resident. Holding
/// each tile's raw pixels (16 KiB per 64×64 tile) cost ~70× the records here, and ~445 MiB on the
/// live board's 66 images.
#[test]
fn restored_images_and_image_tombstones_hold_about_their_record_size() {
    const N: u32 = 6;
    let mut records = Vec::new();
    for i in 0..N {
        records.push((image_record(&format!("tickets/tk_{i}/shot.png"), i, false), true));
        records.push((image_record(&format!("tickets/tk_{i}/old.png"), N + i, true), false));
    }
    let record_bytes: usize =
        records.iter().map(|((r, _), _)| postcard::to_allocvec(r).expect("encodes").len()).sum();
    let raw_bytes = 2 * N as usize * 512 * 320 * 4;

    let mut syncer = Syncer::new("restorer");
    for ((rec, png), on_disk) in records {
        let file = on_disk.then_some(png);
        let restored = syncer.restore(rec, file.as_deref(), 0);
        assert!(matches!(restored, Restored::Clean), "a record matching its file restores clean");
    }
    // What the syncer holds: the bytes freed by dropping it.
    let with_syncer = LIVE.load(Relaxed);
    drop(syncer);
    let held = with_syncer - LIVE.load(Relaxed);

    eprintln!("records {record_bytes} B, raw pixels {raw_bytes} B, held after restore {held} B");
    assert!(record_bytes * 8 < raw_bytes, "the test images compress like screenshots");
    assert!(
        held <= 2 * record_bytes,
        "restoring {record_bytes} B of image records holds {held} B (raw pixels: {raw_bytes} B)"
    );
}
