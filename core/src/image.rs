//! PNG codec + tile CRDT for image merge (DESIGN.md §17.4).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

use serde::{Deserialize, Serialize};

/// Tile edge, in pixels. Images are partitioned into a grid of `TILE × TILE`
/// RGBA8 tiles; each tile is an independent last-writer-wins register.
pub const TILE: u32 = 64;
/// Longest allowed side of a decodable image, in pixels.
pub const MAX_SIDE: u32 = 16_384;
/// Largest allowed pixel count (width × height) of a decodable image — a 5K
/// screenshot (5120×2880 ≈ 14.75 MP) fits.
pub const MAX_PIXELS: u64 = 16_777_216;
/// Cap on the decoder's own allocations, independent of the dimension checks
/// above (guards against e.g. a crafted IDAT stream).
const DECODE_LIMIT_BYTES: usize = 96 << 20;

/// A decoded image: `w × h` RGBA8 pixels, `px.len() == w * h * 4`.
#[derive(Clone, Debug, PartialEq)]
pub struct Rgba {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

/// Decode a PNG into RGBA8. Rejects anything that isn't a single still frame
/// within [`MAX_SIDE`] / [`MAX_PIXELS`]: APNG (animation would be dropped by
/// re-encoding), zero-sized images, and oversize images. Palette, grayscale,
/// 16-bit and sub-byte depths are all expanded/normalized to RGBA8 by the
/// decoder's transformations; any other reported color type (there shouldn't
/// be one left) is also rejected.
pub fn decode_rgba(bytes: &[u8]) -> Option<Rgba> {
    let limits = png::Limits { bytes: DECODE_LIMIT_BYTES };
    let decoder = png::Decoder::new_with_limits(Cursor::new(bytes), limits);
    let mut decoder = decoder;
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;

    let info = reader.info();
    if info.animation_control.is_some() {
        return None;
    }
    let (w, h) = (info.width, info.height);
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
        return None;
    }
    if w as u64 * h as u64 > MAX_PIXELS {
        return None;
    }

    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let frame_info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(frame_info.buffer_size());

    let px = match frame_info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(buf.len() * 2);
            for chunk in buf.chunks_exact(2) {
                let (g, a) = (chunk[0], chunk[1]);
                out.extend_from_slice(&[g, g, g, a]);
            }
            out
        }
        _ => return None,
    };

    Some(Rgba { w, h, px })
}

/// Encode RGBA8 pixels as a PNG, canonically: 8-bit RGBA, balanced
/// compression, adaptive filtering. Every merge re-encodes this way so the
/// same pixels always produce the same bytes (`canonical_encode_is_deterministic`).
/// Returns an empty `Vec` on any encoder error (e.g. `px.len()` mismatched
/// with `w * h * 4`).
pub fn encode_rgba(w: u32, h: u32, px: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Balanced);
        encoder.set_filter(png::Filter::Adaptive);
        let writer = match encoder.write_header() {
            Ok(w) => w,
            Err(_) => return Vec::new(),
        };
        let mut writer = writer;
        if writer.write_image_data(px).is_err() {
            return Vec::new();
        }
        if writer.finish().is_err() {
            return Vec::new();
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tile CRDT: `TileImage` — a per-tile last-writer-wins register image, synced
// as a `(w,h)` size register plus a `BTreeMap` of 64×64 tiles. See the module
// doc and DESIGN.md §17.4 for the model.
// ---------------------------------------------------------------------------

/// A last-writer-wins stamp: higher version wins; ties break on the larger
/// hash (same convention as `rsync.rs` / `lww_record.rs`).
type Stamp = (u64, [u8; 16]);
/// The stamp of "nothing stored" — smaller than any real stamp.
const ABSENT: Stamp = (0, [0; 16]);
/// Raw byte length of one 64×64 RGBA8 tile.
const TILE_BYTES: usize = (TILE * TILE * 4) as usize;
/// Exclusive upper bound on a tile coordinate (`MAX_SIDE / TILE` = 256):
/// coordinates at or beyond this are rejected on merge.
const MAX_TILE_COORD: u16 = (MAX_SIDE / TILE) as u16;

/// One stored 64×64 tile: always `TILE_BYTES` long, zero outside the image
/// it was last extracted from.
#[derive(Clone, Debug, PartialEq)]
struct Tile {
    version: u64,
    hash: [u8; 16],
    px: Vec<u8>,
}

impl Tile {
    fn stamp(&self) -> Stamp {
        (self.version, self.hash)
    }
}

/// The image size LWW register. Its stamp is `(version, dims_hash(w, h))`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Dims {
    w: u32,
    h: u32,
    version: u64,
}

impl Dims {
    fn stamp(&self) -> Stamp {
        (self.version, dims_hash(self.w, self.h))
    }
}

/// State-vector payload for [`ImageSv::Grid`]: every stamp this replica
/// holds, so a peer can diff and send only what's missing or newer.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Advert {
    dims: Option<(u64, [u8; 16])>,
    tiles: Vec<(u16, u16, u64, [u8; 16])>,
}

/// The image strategy's state advertisement, on the wire.
///
/// WIRE: postcard by variant index — append-only (pinned by
/// `sv_variants_are_pinned`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum ImageSv {
    /// A single hash over the whole advert — cheap to compare, but a
    /// mismatch can't say which tiles differ.
    Digest([u8; 16]),
    /// Every tile's stamp — lets the peer compute an exact diff.
    Grid(Advert),
}

/// A patch on the wire (`take_push` / `full_patch` / `delta_since` /
/// `merge`): a Lamport clock plus zero or more winning dims/tile updates.
/// Tile bytes are `encode_rgba(TILE, TILE, px)`.
#[derive(Serialize, Deserialize)]
struct Patch {
    clock: u64,
    dims: Option<(u32, u32, u64)>,
    tiles: Vec<(u16, u16, u64, Vec<u8>)>,
}

/// A PNG image merged as a grid of independently last-writer-wins 64×64
/// tiles (DESIGN.md §17.4). `observe` feeds it the current file bytes after
/// a local edit; `merge` applies a peer's patch; `materialize` renders the
/// current state back to PNG bytes.
#[derive(Clone, Debug, Default)]
pub struct TileImage {
    dims: Option<Dims>,
    tiles: BTreeMap<(u16, u16), Tile>,
    clock: u64,
    dirty: BTreeSet<(u16, u16)>,
    dims_dirty: bool,
}

/// blake3, truncated to 16 bytes — the stamp/hash size used throughout this
/// module (same truncation `rsync.rs` / `lww_record.rs` use).
fn hash16(bytes: &[u8]) -> [u8; 16] {
    let mut out = [0u8; 16];
    out.copy_from_slice(&blake3::hash(bytes).as_bytes()[..16]);
    out
}

/// The size register's content hash: `hash16(w.to_le ‖ h.to_le)`.
fn dims_hash(w: u32, h: u32) -> [u8; 16] {
    let mut buf = [0u8; 8];
    buf[..4].copy_from_slice(&w.to_le_bytes());
    buf[4..].copy_from_slice(&h.to_le_bytes());
    hash16(&buf)
}

/// The tile grid an image of size `w × h` occupies: `(ceil(w/TILE), ceil(h/TILE))`.
fn grid(w: u32, h: u32) -> (u16, u16) {
    (((w + TILE - 1) / TILE) as u16, ((h + TILE - 1) / TILE) as u16)
}

/// An all-zero tile, used as the "stored tile" when none exists yet.
fn zero_tile() -> Vec<u8> {
    vec![0u8; TILE_BYTES]
}

/// Copy tile `(tx, ty)` out of `img`: zero-filled `TILE_BYTES`, then the rows
/// and columns that actually fall inside `img`'s bounds (a tile straddling
/// the edge is partially zero).
fn extract_tile(img: &Rgba, tx: u16, ty: u16) -> Vec<u8> {
    let mut out = vec![0u8; TILE_BYTES];
    let x0 = tx as u32 * TILE;
    let y0 = ty as u32 * TILE;
    let vw = TILE.min(img.w.saturating_sub(x0));
    let vh = TILE.min(img.h.saturating_sub(y0));
    for row in 0..vh {
        let src_start = (((y0 + row) * img.w + x0) * 4) as usize;
        let src_end = src_start + (vw * 4) as usize;
        let dst_start = (row * TILE * 4) as usize;
        let dst_end = dst_start + (vw * 4) as usize;
        out[dst_start..dst_end].copy_from_slice(&img.px[src_start..src_end]);
    }
    out
}

/// Compare two `TILE_BYTES` buffers for tile `(tx, ty)`, but only over the
/// region that's actually visible at size `w × h` — the part of a boundary
/// tile that falls outside the current image doesn't have to match (it's
/// hidden, not required to be zero: see `TileImage::observe`).
fn visible_eq(a: &[u8], b: &[u8], tx: u16, ty: u16, w: u32, h: u32) -> bool {
    let x0 = tx as u32 * TILE;
    let y0 = ty as u32 * TILE;
    let vw = TILE.min(w.saturating_sub(x0));
    let vh = TILE.min(h.saturating_sub(y0));
    for row in 0..vh {
        let start = (row * TILE * 4) as usize;
        let end = start + (vw * 4) as usize;
        if a[start..end] != b[start..end] {
            return false;
        }
    }
    true
}

impl TileImage {
    /// An empty image: no size, no tiles.
    pub fn new() -> Self {
        Self::default()
    }

    /// True if this image has never been observed or merged into (no size
    /// register set yet).
    pub fn is_empty(&self) -> bool {
        self.dims.is_none()
    }

    /// The Lamport clock: the highest version this replica has assigned or
    /// adopted.
    pub fn clock(&self) -> u64 {
        self.clock
    }

    /// Raise the clock to at least `floor`, without creating a version (used
    /// when resurrecting a path that was tombstoned at a higher version).
    pub fn raise_clock(&mut self, floor: u64) {
        self.clock = self.clock.max(floor);
    }

    /// Feed the current file bytes in after a local edit. Decodes `bytes`,
    /// diffs every tile (and the size) against what's stored, and bumps the
    /// changed ones to a fresh local version. Returns whether anything
    /// changed — `false` for empty/undecodable bytes or a canonical re-observe.
    pub fn observe(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        let Some(img) = decode_rgba(bytes) else {
            return false;
        };
        let v = self.clock + 1;
        let mut changed = false;

        let same_size = self.dims.is_some_and(|d| d.w == img.w && d.h == img.h);
        if !same_size {
            self.dims = Some(Dims { w: img.w, h: img.h, version: v });
            self.dims_dirty = true;
            changed = true;
        }

        let (gx, gy) = grid(img.w, img.h);
        let zero = zero_tile();
        for tx in 0..gx {
            for ty in 0..gy {
                let fresh = extract_tile(&img, tx, ty);
                let stored = self.tiles.get(&(tx, ty)).map_or(zero.as_slice(), |t| t.px.as_slice());
                if !visible_eq(&fresh, stored, tx, ty, img.w, img.h) {
                    let hash = hash16(&fresh);
                    self.tiles.insert((tx, ty), Tile { version: v, hash, px: fresh });
                    self.dirty.insert((tx, ty));
                    changed = true;
                }
            }
        }

        if changed {
            self.clock = v;
        }
        changed
    }

    /// Everything changed since the last `take_push` (the eager push
    /// watermark): a postcard `Patch` with the dirty dims (if any) and the
    /// dirty tiles. `None`, and the dirty flags untouched, if nothing changed.
    pub fn take_push(&mut self) -> Option<Vec<u8>> {
        if !self.dims_dirty && self.dirty.is_empty() {
            return None;
        }
        let dims = if self.dims_dirty { self.dims.map(|d| (d.w, d.h, d.version)) } else { None };
        let tiles = self
            .dirty
            .iter()
            .filter_map(|&(tx, ty)| {
                self.tiles.get(&(tx, ty)).map(|t| (tx, ty, t.version, encode_rgba(TILE, TILE, &t.px)))
            })
            .collect();
        self.dirty.clear();
        self.dims_dirty = false;
        Some(postcard::to_allocvec(&Patch { clock: self.clock, dims, tiles }).unwrap_or_default())
    }

    /// Every tile plus the current dims, as a postcard `Patch` — a full
    /// catch-up for a fresh joiner. `None` if there's no state at all.
    pub fn full_patch(&self) -> Option<Vec<u8>> {
        if self.dims.is_none() && self.tiles.is_empty() {
            return None;
        }
        let dims = self.dims.map(|d| (d.w, d.h, d.version));
        let tiles = self
            .tiles
            .iter()
            .map(|(&(tx, ty), t)| (tx, ty, t.version, encode_rgba(TILE, TILE, &t.px)))
            .collect();
        Some(postcard::to_allocvec(&Patch { clock: self.clock, dims, tiles }).unwrap_or_default())
    }

    /// The durable record payload: `full_patch`, or an empty patch (just the
    /// clock) when there's no state yet.
    pub fn encode_state(&self) -> Vec<u8> {
        self.full_patch().unwrap_or_else(|| {
            postcard::to_allocvec(&Patch { clock: self.clock, dims: None, tiles: Vec::new() })
                .unwrap_or_default()
        })
    }

    /// Rebuild a `TileImage` from `encode_state`'s bytes. `None` only if
    /// postcard parsing fails — an empty-but-valid patch gives an empty image.
    pub fn decode_state(bytes: &[u8]) -> Option<TileImage> {
        let patch: Patch = postcard::from_bytes(bytes).ok()?;
        let mut img = TileImage::new();
        img.apply_patch(patch);
        Some(img)
    }

    /// This replica's state-vector reply (`Grid`): every stamp held, for the
    /// peer to diff against.
    pub fn sv(&self) -> Vec<u8> {
        postcard::to_allocvec(&ImageSv::Grid(self.advert())).unwrap_or_default()
    }

    /// This replica's cheap state-vector reply (`Digest`): one hash over the
    /// whole advert.
    pub fn sv_digest(&self) -> Vec<u8> {
        postcard::to_allocvec(&ImageSv::Digest(self.digest())).unwrap_or_default()
    }

    /// Parse a state-vector reply off the wire. `None` on malformed bytes.
    pub fn parse_sv(bytes: &[u8]) -> Option<ImageSv> {
        postcard::from_bytes(bytes).ok()
    }

    /// The `Advert` this replica holds: a `BTreeMap`-ordered list of every
    /// dims/tile stamp.
    fn advert(&self) -> Advert {
        let dims = self.dims.map(|d| (d.version, dims_hash(d.w, d.h)));
        let tiles = self.tiles.iter().map(|(&(tx, ty), t)| (tx, ty, t.version, t.hash)).collect();
        Advert { dims, tiles }
    }

    /// `hash16` over the postcard-encoded advert — the `Digest` payload.
    fn digest(&self) -> [u8; 16] {
        hash16(&postcard::to_allocvec(&self.advert()).unwrap_or_default())
    }

    /// What this replica has that `sv` (a peer's state-vector reply) lacks or
    /// is stale on. `Grid`: dims/tiles whose stamp here beats theirs (or
    /// `ABSENT`, if they don't hold the path at all). `Digest`, or malformed
    /// bytes: `None` — a digest mismatch alone can't say what to send.
    pub fn delta_since(&self, sv: &[u8]) -> Option<Vec<u8>> {
        let ImageSv::Grid(theirs) = Self::parse_sv(sv)? else {
            return None;
        };
        let their_dims = theirs.dims.unwrap_or(ABSENT);
        let dims = match self.dims {
            Some(d) if d.stamp() > their_dims => Some((d.w, d.h, d.version)),
            _ => None,
        };
        let their_tiles: BTreeMap<(u16, u16), Stamp> =
            theirs.tiles.into_iter().map(|(tx, ty, v, h)| ((tx, ty), (v, h))).collect();
        let tiles: Vec<(u16, u16, u64, Vec<u8>)> = self
            .tiles
            .iter()
            .filter(|(k, t)| t.stamp() > *their_tiles.get(k).unwrap_or(&ABSENT))
            .map(|(&(tx, ty), t)| (tx, ty, t.version, encode_rgba(TILE, TILE, &t.px)))
            .collect();
        if dims.is_none() && tiles.is_empty() {
            return None;
        }
        Some(postcard::to_allocvec(&Patch { clock: self.clock, dims, tiles }).unwrap_or_default())
    }

    /// Apply an incoming patch's winning dims/tiles, raise the clock, but
    /// never touch `dirty`. Shared by `merge` (parses `bytes` first) and
    /// `decode_state` (restoring an already-parsed patch).
    fn apply_patch(&mut self, patch: Patch) -> bool {
        let mut changed = false;
        let mut new_clock = self.clock.max(patch.clock);

        if let Some((w, h, version)) = patch.dims {
            new_clock = new_clock.max(version);
            let in_range = (1..=MAX_SIDE).contains(&w)
                && (1..=MAX_SIDE).contains(&h)
                && w as u64 * h as u64 <= MAX_PIXELS;
            if in_range {
                let incoming = (version, dims_hash(w, h));
                let current = self.dims.map_or(ABSENT, |d| d.stamp());
                if incoming > current {
                    self.dims = Some(Dims { w, h, version });
                    changed = true;
                }
            }
        }

        for (tx, ty, version, bytes) in patch.tiles {
            new_clock = new_clock.max(version);
            if tx >= MAX_TILE_COORD || ty >= MAX_TILE_COORD || version < 1 {
                continue;
            }
            let Some(decoded) = decode_rgba(&bytes) else {
                continue;
            };
            if decoded.w != TILE || decoded.h != TILE {
                continue;
            }
            let hash = hash16(&decoded.px);
            let incoming = (version, hash);
            let current = self.tiles.get(&(tx, ty)).map_or(ABSENT, |t| t.stamp());
            if incoming > current {
                self.tiles.insert((tx, ty), Tile { version, hash, px: decoded.px });
                changed = true;
            }
        }

        self.clock = new_clock;
        changed
    }

    /// Merge a peer's patch (from `take_push`, `full_patch` or
    /// `delta_since`). Adopts each dims/tile update that beats what's
    /// currently stored (by LWW stamp), rejects out-of-range or undecodable
    /// entries, and raises the clock. Returns whether anything was adopted.
    /// `false` on malformed bytes.
    pub fn merge(&mut self, patch: &[u8]) -> bool {
        match postcard::from_bytes::<Patch>(patch) {
            Ok(p) => self.apply_patch(p),
            Err(_) => false,
        }
    }

    /// True if every dims/tile stamp `self` holds is ≤ `other`'s matching
    /// stamp (`ABSENT` counts as smallest) — i.e. `other` has fully caught up
    /// with (or passed) everything `self` knows.
    pub fn dominated_by(&self, other: &TileImage) -> bool {
        let self_dims = self.dims.map_or(ABSENT, |d| d.stamp());
        let other_dims = other.dims.map_or(ABSENT, |d| d.stamp());
        if self_dims > other_dims {
            return false;
        }
        for (k, t) in &self.tiles {
            let other_stamp = other.tiles.get(k).map_or(ABSENT, |t| t.stamp());
            if t.stamp() > other_stamp {
                return false;
            }
        }
        true
    }

    /// Render the current visible pixels: a `w × h` RGBA8 buffer built from
    /// each tile's visible region (a missing tile renders as zero/transparent).
    /// `None` if there's no size register yet.
    pub fn pixels(&self) -> Option<Rgba> {
        let d = self.dims?;
        let mut px = vec![0u8; (d.w as u64 * d.h as u64 * 4) as usize];
        let (gx, gy) = grid(d.w, d.h);
        for tx in 0..gx {
            for ty in 0..gy {
                let Some(tile) = self.tiles.get(&(tx, ty)) else {
                    continue;
                };
                let x0 = tx as u32 * TILE;
                let y0 = ty as u32 * TILE;
                let vw = TILE.min(d.w - x0);
                let vh = TILE.min(d.h - y0);
                for row in 0..vh {
                    let dst_start = (((y0 + row) * d.w + x0) * 4) as usize;
                    let dst_end = dst_start + (vw * 4) as usize;
                    let src_start = (row * TILE * 4) as usize;
                    let src_end = src_start + (vw * 4) as usize;
                    px[dst_start..dst_end].copy_from_slice(&tile.px[src_start..src_end]);
                }
            }
        }
        Some(Rgba { w: d.w, h: d.h, px })
    }

    /// The current state as canonical PNG bytes (`encode_rgba` of `pixels`),
    /// or an empty `Vec` if there's no size register yet.
    pub fn materialize(&self) -> Vec<u8> {
        self.pixels().map(|r| encode_rgba(r.w, r.h, &r.px)).unwrap_or_default()
    }

    /// A pixel-content hash independent of the PNG encoder: `blake3(b"")`
    /// when empty, else `blake3("riftpipe/image/v1\0" ‖ w.le ‖ h.le ‖ RGBA)`.
    pub fn fingerprint(&self) -> [u8; 32] {
        match self.pixels() {
            None => *blake3::hash(b"").as_bytes(),
            Some(r) => {
                let mut h = blake3::Hasher::new();
                h.update(b"riftpipe/image/v1\0");
                h.update(&r.w.to_le_bytes());
                h.update(&r.h.to_le_bytes());
                h.update(&r.px);
                *h.finalize().as_bytes()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a source PNG with an explicit color type/depth, to exercise
    /// `decode_rgba`'s normalization to RGBA8.
    fn write_png(width: u32, height: u32, color: png::ColorType, depth: png::BitDepth, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(depth);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(data).unwrap();
            writer.finish().unwrap();
        }
        out
    }

    #[test]
    fn canonical_encode_is_deterministic() {
        let w = 4;
        let h = 3;
        let px: Vec<u8> = (0..(w * h * 4) as u32).map(|i| (i % 256) as u8).collect();
        let a = encode_rgba(w, h, &px);
        let b = encode_rgba(w, h, &px);
        assert_eq!(a, b);
        let decoded = decode_rgba(&a).expect("round-trips");
        assert_eq!(decoded, Rgba { w, h, px });
    }

    #[test]
    fn gray_palette_16bit_and_1bit_normalize_to_rgba8() {
        // gray8 [10, 200] -> two 1x1... actually encode as a 2x1 gray8 image.
        let gray8 = write_png(2, 1, png::ColorType::Grayscale, png::BitDepth::Eight, &[10, 200]);
        let decoded = decode_rgba(&gray8).unwrap();
        assert_eq!(decoded.w, 2);
        assert_eq!(decoded.h, 1);
        assert_eq!(decoded.px, vec![10, 10, 10, 255, 200, 200, 200, 255]);

        // rgb16: one pixel, high byte 0xAB / 0xCD / 0xEF -> stripped to high bytes + alpha 255.
        let rgb16 = write_png(
            1,
            1,
            png::ColorType::Rgb,
            png::BitDepth::Sixteen,
            &[0xAB, 0x00, 0xCD, 0x00, 0xEF, 0x00],
        );
        let decoded = decode_rgba(&rgb16).unwrap();
        assert_eq!(decoded.px, vec![0xAB, 0xCD, 0xEF, 255]);

        // palette + tRNS: index 0 -> red opaque, index 1 -> blue with alpha 128.
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, 2, 1);
            encoder.set_color(png::ColorType::Indexed);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_palette(vec![255, 0, 0, 0, 0, 255]);
            encoder.set_trns(vec![255, 128]);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[0, 1]).unwrap();
            writer.finish().unwrap();
        }
        let decoded = decode_rgba(&out).unwrap();
        assert_eq!(decoded.px, vec![255, 0, 0, 255, 0, 0, 255, 128]);

        // 1-bit gray 0b1010_0000 (2 pixels, padded to a byte) -> white, black.
        let gray1 = write_png(2, 1, png::ColorType::Grayscale, png::BitDepth::One, &[0b1000_0000]);
        let decoded = decode_rgba(&gray1).unwrap();
        assert_eq!(decoded.px, vec![255, 255, 255, 255, 0, 0, 0, 255]);
    }

    #[test]
    fn junk_apng_and_oversize_are_rejected() {
        assert!(decode_rgba(b"not a png").is_none());

        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_animated(2, 0).unwrap();
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[1, 2, 3, 4]).unwrap();
            writer.write_image_data(&[5, 6, 7, 8]).unwrap();
            writer.finish().unwrap();
        }
        assert!(decode_rgba(&out).is_none());

        let oversize = write_png(
            16385,
            1,
            png::ColorType::Grayscale,
            png::BitDepth::Eight,
            &vec![0u8; 16385],
        );
        assert!(decode_rgba(&oversize).is_none());
    }

    // -- TileImage tests ----------------------------------------------------

    /// A solid-color `w × h` image.
    fn solid(w: u32, h: u32, c: [u8; 4]) -> Rgba {
        let mut px = Vec::with_capacity((w as usize) * (h as usize) * 4);
        for _ in 0..(w as usize * h as usize) {
            px.extend_from_slice(&c);
        }
        Rgba { w, h, px }
    }

    /// Fill the half-open rectangle `[x0,x1) × [y0,y1)` of `img` with `c`.
    fn fill(img: &mut Rgba, x0: u32, y0: u32, x1: u32, y1: u32, c: [u8; 4]) {
        for y in y0..y1 {
            for x in x0..x1 {
                let idx = (((y * img.w) + x) * 4) as usize;
                img.px[idx..idx + 4].copy_from_slice(&c);
            }
        }
    }

    /// The RGBA color at `(x, y)`.
    fn px(img: &Rgba, x: u32, y: u32) -> [u8; 4] {
        let idx = (((y * img.w) + x) * 4) as usize;
        [img.px[idx], img.px[idx + 1], img.px[idx + 2], img.px[idx + 3]]
    }

    /// Sync both ways, twice, via the state-vector diff path (mirrors
    /// `lww_record.rs`'s heartbeat reconcile loop).
    fn reconcile(a: &mut TileImage, b: &mut TileImage) {
        for _ in 0..2 {
            if let Some(d) = a.delta_since(&b.sv()) {
                b.merge(&d);
            }
            if let Some(d) = b.delta_since(&a.sv()) {
                a.merge(&d);
            }
        }
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    /// Re-observing the canonical materialization — or a palette PNG with
    /// the same pixels — is a no-op.
    #[test]
    fn canonical_reobserve_is_noop() {
        let mut img = TileImage::new();
        let base = solid(8, 8, WHITE);
        assert!(img.observe(&encode_rgba(base.w, base.h, &base.px)));

        assert!(!img.observe(&img.materialize()));

        // A palette-encoded PNG with the same pixels is still a no-op.
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, 8, 8);
            encoder.set_color(png::ColorType::Indexed);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_palette(vec![255, 255, 255]);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[0u8; 64]).unwrap();
            writer.finish().unwrap();
        }
        assert!(!img.observe(&out));
    }

    /// Concurrent edits to different tiles of a shared base both survive.
    #[test]
    fn different_tiles_both_survive() {
        let mut a = TileImage::new();
        let mut b = TileImage::new();
        let base = solid(128, 128, WHITE);
        let base_png = encode_rgba(base.w, base.h, &base.px);
        a.observe(&base_png);
        b.observe(&base_png);
        reconcile(&mut a, &mut b);

        let mut a_img = base.clone();
        fill(&mut a_img, 0, 0, 64, 64, RED);
        a.observe(&encode_rgba(a_img.w, a_img.h, &a_img.px));

        let mut b_img = base.clone();
        fill(&mut b_img, 64, 64, 128, 128, BLUE);
        b.observe(&encode_rgba(b_img.w, b_img.h, &b_img.px));

        reconcile(&mut a, &mut b);

        let a_px = a.pixels().unwrap();
        let b_px = b.pixels().unwrap();
        assert_eq!(px(&a_px, 10, 10), RED);
        assert_eq!(px(&a_px, 70, 70), BLUE);
        assert_eq!(px(&b_px, 10, 10), RED);
        assert_eq!(px(&b_px, 70, 70), BLUE);
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.digest(), b.digest());
    }

    /// Two concurrent edits to the *same* tile converge deterministically:
    /// equal versions tie-break on the larger hash; a later, higher version
    /// then wins outright.
    #[test]
    fn same_tile_conflict_is_lww() {
        let mut a = TileImage::new();
        let mut b = TileImage::new();
        let base = solid(64, 64, WHITE);
        let base_png = encode_rgba(base.w, base.h, &base.px);
        a.observe(&base_png);
        b.observe(&base_png);
        reconcile(&mut a, &mut b);

        let mut a_img = base.clone();
        fill(&mut a_img, 0, 0, 64, 64, RED);
        a.observe(&encode_rgba(a_img.w, a_img.h, &a_img.px)); // version 2 on both: a tie

        let mut b_img = base.clone();
        fill(&mut b_img, 0, 0, 64, 64, BLUE);
        b.observe(&encode_rgba(b_img.w, b_img.h, &b_img.px));

        reconcile(&mut a, &mut b);
        assert_eq!(a.fingerprint(), b.fingerprint(), "diverged");

        let red_hash = hash16(&extract_tile(&a_img, 0, 0));
        let blue_hash = hash16(&extract_tile(&b_img, 0, 0));
        let expect = if red_hash > blue_hash { RED } else { BLUE };
        assert_eq!(px(&a.pixels().unwrap(), 0, 0), expect);

        // A strictly later edit (higher version) wins regardless of hash.
        let mut b_img2 = base.clone();
        fill(&mut b_img2, 0, 0, 64, 64, [1, 2, 3, 255]);
        b.observe(&encode_rgba(b_img2.w, b_img2.h, &b_img2.px));
        reconcile(&mut a, &mut b);
        assert_eq!(px(&a.pixels().unwrap(), 0, 0), [1, 2, 3, 255]);
        assert_eq!(px(&b.pixels().unwrap(), 0, 0), [1, 2, 3, 255]);
    }

    /// Growing the image and a concurrent edit to an existing tile both
    /// survive the merge.
    #[test]
    fn dimension_change_merges_with_concurrent_tile_edit() {
        let mut a = TileImage::new();
        let mut b = TileImage::new();
        let base = solid(128, 128, WHITE);
        let base_png = encode_rgba(base.w, base.h, &base.px);
        a.observe(&base_png);
        b.observe(&base_png);
        reconcile(&mut a, &mut b);

        let mut grown = solid(192, 128, WHITE);
        // Copy the original content into the top-left so the base is unchanged.
        for y in 0..128 {
            for x in 0..128 {
                let c = px(&base, x, y);
                let idx = (((y * grown.w) + x) * 4) as usize;
                grown.px[idx..idx + 4].copy_from_slice(&c);
            }
        }
        a.observe(&encode_rgba(grown.w, grown.h, &grown.px));

        let mut b_img = base.clone();
        fill(&mut b_img, 0, 0, 64, 64, RED);
        b.observe(&encode_rgba(b_img.w, b_img.h, &b_img.px));

        reconcile(&mut a, &mut b);

        let a_px = a.pixels().unwrap();
        assert_eq!(a_px.w, 192);
        assert_eq!(a_px.h, 128);
        assert_eq!(px(&a_px, 10, 10), RED);
        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    /// Shrinking the image hides a concurrent edit to a tile that's now
    /// outside the visible bounds; both sides converge to the same
    /// (smaller) fingerprint.
    #[test]
    fn shrink_hides_concurrent_edit_outside() {
        let mut a = TileImage::new();
        let mut b = TileImage::new();
        let base = solid(128, 128, WHITE);
        let base_png = encode_rgba(base.w, base.h, &base.px);
        a.observe(&base_png);
        b.observe(&base_png);
        reconcile(&mut a, &mut b);

        let shrunk = solid(64, 64, WHITE);
        a.observe(&encode_rgba(shrunk.w, shrunk.h, &shrunk.px));

        let mut b_img = base.clone();
        fill(&mut b_img, 64, 64, 128, 128, BLUE); // tile (1,1), outside the shrunk image
        b.observe(&encode_rgba(b_img.w, b_img.h, &b_img.px));

        reconcile(&mut a, &mut b);

        assert_eq!(a.fingerprint(), b.fingerprint());
        let a_px = a.pixels().unwrap();
        assert_eq!(a_px.w, 64);
        assert_eq!(a_px.h, 64);
    }

    /// Three replicas each edit a different tile of a shared base;
    /// delivering their push and full patches in any order (plus repeats)
    /// converges to the same fingerprint and digest.
    #[test]
    fn convergence_under_reordering() {
        let base = solid(128, 128, WHITE);
        let base_png = encode_rgba(base.w, base.h, &base.px);

        let edits: [([u8; 4], (u32, u32, u32, u32)); 3] =
            [(RED, (0, 0, 64, 64)), (BLUE, (64, 0, 128, 64)), ([1, 2, 3, 255], (0, 64, 64, 128))];

        let mut push_patches = Vec::new();
        let mut full_patches = Vec::new();
        for (color, (x0, y0, x1, y1)) in edits {
            let mut r = TileImage::new();
            r.observe(&base_png);
            r.take_push(); // clear the baseline dirty set
            let mut edited = base.clone();
            fill(&mut edited, x0, y0, x1, y1, color);
            r.observe(&encode_rgba(edited.w, edited.h, &edited.px));
            push_patches.push(r.take_push().expect("one dirty tile"));
            full_patches.push(r.full_patch().expect("non-empty state"));
        }

        // All 6 push + full patches together are mutually consistent and
        // idempotent: every rotation of delivery order (plus re-delivering
        // the first patch of each rotation as a duplicate) converges to the
        // same materialized image as a straightforward merge of the three
        // full patches (full patches carry dims; push patches carry only the
        // one edited tile each, which the full patches already include).
        let patches: [Vec<u8>; 6] = [
            push_patches[0].clone(),
            push_patches[1].clone(),
            push_patches[2].clone(),
            full_patches[0].clone(),
            full_patches[1].clone(),
            full_patches[2].clone(),
        ];

        let mut truth = TileImage::new();
        for p in &full_patches {
            truth.merge(p);
        }
        let expect = (truth.fingerprint(), truth.digest());

        for rot in 0..6 {
            let mut replica = TileImage::new();
            for i in 0..6 {
                replica.merge(&patches[(i + rot) % 6]);
            }
            // A duplicate delivery of an already-applied patch changes nothing.
            let before = (replica.fingerprint(), replica.digest());
            replica.merge(&patches[rot % 6]);
            assert_eq!((replica.fingerprint(), replica.digest()), before, "duplicate merge must be a no-op");
            assert_eq!((replica.fingerprint(), replica.digest()), expect, "rotation {rot} must converge");
        }
    }

    /// A one-pixel edit ships exactly one changed tile, much smaller than a
    /// full catch-up patch.
    #[test]
    fn push_ships_only_changed_tiles() {
        let mut img = TileImage::new();
        let base = solid(256, 256, WHITE);
        img.observe(&encode_rgba(base.w, base.h, &base.px));
        img.take_push();

        let mut edited = base.clone();
        fill(&mut edited, 10, 10, 11, 11, RED); // one pixel, inside tile (0,0)
        img.observe(&encode_rgba(edited.w, edited.h, &edited.px));

        let push = img.take_push().expect("one dirty tile");
        let patch: Patch = postcard::from_bytes(&push).unwrap();
        assert_eq!(patch.tiles.len(), 1);

        let full = img.full_patch().unwrap();
        assert!(push.len() < full.len() / 4, "push {} full {}", push.len(), full.len());
    }

    /// A fresh joiner (no state at all) receives everything via the `Grid`
    /// state-vector pull path.
    #[test]
    fn fresh_joiner_gets_everything_via_grid() {
        let mut a = TileImage::new();
        let b = TileImage::new();
        let base = solid(128, 128, WHITE);
        a.observe(&encode_rgba(base.w, base.h, &base.px));

        let d = a.delta_since(&b.sv()).expect("fresh joiner needs everything");
        let mut b = b;
        assert!(b.merge(&d));
        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    /// `encode_state` / `decode_state` round-trip the full image state,
    /// including the clock.
    #[test]
    fn state_round_trips() {
        let mut a = TileImage::new();
        let base = solid(128, 128, WHITE);
        a.observe(&encode_rgba(base.w, base.h, &base.px));
        let mut edited = base.clone();
        fill(&mut edited, 0, 0, 64, 64, RED);
        a.observe(&encode_rgba(edited.w, edited.h, &edited.px));

        let state = a.encode_state();
        let b = TileImage::decode_state(&state).expect("valid state parses");
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert_eq!(a.digest(), b.digest());
        assert_eq!(a.clock(), b.clock());

        // An empty image's state also round-trips.
        let empty = TileImage::new();
        let empty_state = empty.encode_state();
        let back = TileImage::decode_state(&empty_state).unwrap();
        assert!(back.is_empty());
    }

    /// `dominated_by` tells a stale copy (behind on some stamp) from one
    /// that's fully caught up.
    #[test]
    fn dominated_by_detects_stale_copies() {
        let mut a = TileImage::new();
        let base = solid(128, 128, WHITE);
        a.observe(&encode_rgba(base.w, base.h, &base.px));

        let mut b = a.clone();
        assert!(a.dominated_by(&b)); // identical: trivially dominated

        let mut edited = base.clone();
        fill(&mut edited, 0, 0, 64, 64, RED);
        b.observe(&encode_rgba(edited.w, edited.h, &edited.px));
        assert!(a.dominated_by(&b), "b strictly advanced past a");
        assert!(!b.dominated_by(&a), "a is stale relative to b");

        edited = base;
        fill(&mut edited, 64, 64, 128, 128, BLUE);
        a.observe(&encode_rgba(edited.w, edited.h, &edited.px));
        assert!(!a.dominated_by(&b), "a and b now hold concurrent, incomparable edits");
        assert!(!b.dominated_by(&a));
    }

    /// Malformed input is rejected everywhere, not panicked on: junk bytes,
    /// an out-of-range tile coordinate, and out-of-range dims.
    #[test]
    fn junk_is_rejected() {
        let mut img = TileImage::new();
        assert!(!img.merge(b"x"));
        assert!(img.delta_since(b"x").is_none());

        let tile_bytes = encode_rgba(TILE, TILE, &zero_tile());
        let bad_coord = Patch { clock: 1, dims: None, tiles: vec![(300, 0, 1, tile_bytes)] };
        assert!(!img.merge(&postcard::to_allocvec(&bad_coord).unwrap()));
        assert!(img.tiles.is_empty());

        let bad_dims_zero = Patch { clock: 1, dims: Some((0, 10, 1)), tiles: vec![] };
        assert!(!img.merge(&postcard::to_allocvec(&bad_dims_zero).unwrap()));
        let bad_dims_huge = Patch { clock: 1, dims: Some((20_000, 10, 1)), tiles: vec![] };
        assert!(!img.merge(&postcard::to_allocvec(&bad_dims_huge).unwrap()));
        assert!(img.dims.is_none());
    }

    /// The `ImageSv` wire tag is pinned: `Digest` = 0, `Grid` = 1.
    #[test]
    fn sv_variants_are_pinned() {
        let digest = postcard::to_allocvec(&ImageSv::Digest([0; 16])).unwrap();
        assert_eq!(digest[0], 0);
        let grid = postcard::to_allocvec(&ImageSv::Grid(Advert::default())).unwrap();
        assert_eq!(grid[0], 1);
    }
}
