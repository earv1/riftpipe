//! PNG codec + tile CRDT for image merge (DESIGN.md §17.4).

use std::cell::OnceCell;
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
/// The decoder memory cap for one 64×64 wire tile.
const TILE_DECODE_LIMIT_BYTES: usize = 1 << 20;
/// Highest tile/size version accepted from a patch (and the clock's ceiling): far beyond any
/// real edit count, far below `u64::MAX`, so a hostile stamp can't overflow the clock.
pub const MAX_VERSION: u64 = 1 << 62;
/// Rough cap on the tile bytes in one chunked patch (`full_patches` / `deltas_since` /
/// `take_pushes`), so a big image travels as several messages under the mesh's per-message
/// reassembly limit (~15 MiB) instead of one that is dropped.
pub const PATCH_BUDGET: usize = 1 << 20;
/// Most superseded tile hashes (or sizes) remembered per tile (oldest dropped).
const SUPERSEDED_CAP: usize = 8;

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
    decode_with(bytes, DECODE_LIMIT_BYTES, |w, h| {
        w <= MAX_SIDE && h <= MAX_SIDE && w as u64 * h as u64 <= MAX_PIXELS
    })
}

/// Decode one wire tile: exactly `TILE × TILE`, checked from the header before any pixel
/// buffer is allocated (so a tile entry claiming a huge size costs nothing), under a small
/// decoder memory cap. Returns the RGBA8 pixels.
fn decode_tile(bytes: &[u8]) -> Option<Vec<u8>> {
    decode_with(bytes, TILE_DECODE_LIMIT_BYTES, |w, h| w == TILE && h == TILE).map(|r| r.px)
}

/// The shared decoder: `accept(w, h)` vets the header's size before the frame buffer exists.
fn decode_with(bytes: &[u8], limit: usize, accept: impl Fn(u32, u32) -> bool) -> Option<Rgba> {
    let mut decoder = png::Decoder::new_with_limits(Cursor::new(bytes), png::Limits { bytes: limit });
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;

    let info = reader.info();
    if info.animation_control.is_some() {
        return None;
    }
    let (w, h) = (info.width, info.height);
    if w == 0 || h == 0 || !accept(w, h) {
        return None;
    }

    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let frame_info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(frame_info.buffer_size());

    let px = match frame_info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(buf.len() * 2);
            for chunk in buf.as_chunks::<2>().0 {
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

/// One stored 64×64 tile: `png` is its canonical wire encoding, `hash` = `hash16` of its
/// `TILE_BYTES` RGBA pixels (zero outside the image it was last extracted from).
/// `superseded`: hashes of values this tile held before a peer's higher-stamped merge
/// replaced them — a local snapshot still carrying one of them is stale, not an edit.
///
/// The raw pixels aren't kept: 16 KiB per tile against a few hundred bytes of PNG for a typical
/// screenshot tile, so holding them made a board's images cost ~30× their stored size in memory
/// (riftpipe tk_787d862a). [`Tile::px`] decodes them when an edit or a render needs them.
#[derive(Clone, Debug, PartialEq)]
struct Tile {
    version: u64,
    hash: [u8; 16],
    png: Vec<u8>,
    superseded: Vec<[u8; 16]>,
}

impl Tile {
    fn new(version: u64, px: &[u8], superseded: Vec<[u8; 16]>) -> Tile {
        Tile { version, hash: hash16(px), png: encode_rgba(TILE, TILE, px), superseded }
    }

    /// The tile's `TILE_BYTES` RGBA pixels, decoded from `png`. `png` is always our own
    /// `encode_rgba` output or bytes that decoded as a tile when stored, so the decode can't
    /// fail; if it somehow did, the tile renders transparent rather than panicking.
    fn px(&self) -> Vec<u8> {
        decode_tile(&self.png).unwrap_or_else(|| vec![0; TILE_BYTES])
    }

    fn stamp(&self) -> Stamp {
        (self.version, self.hash)
    }
}

/// The image size LWW register. Its stamp is `(version, dims_hash(w, h))`. `superseded`:
/// sizes a peer's higher-stamped merge replaced (as for [`Tile::superseded`]).
#[derive(Clone, Debug, PartialEq)]
struct Dims {
    w: u32,
    h: u32,
    version: u64,
    superseded: Vec<(u32, u32)>,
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
    /// `Digest`, naming the sender (its sync agent id), so a peer that differs can address
    /// its `Grid` to it ([`ImageSv::GridTo`]) instead of every holder answering.
    DigestFrom { digest: [u8; 16], from: String },
    /// `Grid` addressed to one peer (agent id): only that peer answers with a delta, so a
    /// swarm-wide advert doesn't draw one multi-megabyte answer per holder.
    GridTo { advert: Advert, to: String, from: String },
}

type AheadDims = (u32, u32, u64);
type AheadTile<'a> = (u16, u16, u64, &'a [u8]);

/// A patch on the wire (`take_push` / `full_patch` / `delta_since` /
/// `merge`): a Lamport clock plus zero or more winning dims/tile updates.
/// Tile bytes are `encode_rgba(TILE, TILE, px)`.
#[derive(Serialize, Deserialize)]
struct Patch {
    clock: u64,
    dims: Option<(u32, u32, u64)>,
    tiles: Vec<(u16, u16, u64, Vec<u8>)>,
}

/// The durable form (`encode_state` / `decode_state`): a full patch plus the per-tile and
/// size `superseded` lists (local judgement state, never sent).
#[derive(Serialize, Deserialize)]
struct State {
    patch: Patch,
    superseded: Vec<(u16, u16, Vec<[u8; 16]>)>,
    dims_superseded: Vec<(u32, u32)>,
}

/// What [`TileImage::observe_detailed`] found in a snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Observed {
    /// The bytes are not a decodable PNG within the caps (or empty): nothing was observed.
    pub undecodable: bool,
    /// Some tile or the size got a new local version.
    pub changed: bool,
    /// Some tile (or the size) still held a value a peer's merge had already replaced, so it
    /// was NOT taken as an edit: the image now differs from the snapshot, and the caller
    /// should write `materialize()` back over it.
    pub stale: bool,
}

/// A PNG image merged as a grid of independently last-writer-wins 64×64
/// tiles (DESIGN.md §17.4). `observe` feeds it the current file bytes after
/// a local edit; `merge` applies a peer's patch; `materialize` renders the
/// current state back to PNG bytes. The fingerprint and canonical bytes are
/// cached until the next change.
#[derive(Clone, Debug, Default)]
pub struct TileImage {
    dims: Option<Dims>,
    tiles: BTreeMap<(u16, u16), Tile>,
    clock: u64,
    dirty: BTreeSet<(u16, u16)>,
    dims_dirty: bool,
    fp_cache: OnceCell<[u8; 32]>,
    png_cache: OnceCell<Vec<u8>>,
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
    (w.div_ceil(TILE) as u16, h.div_ceil(TILE) as u16)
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
    if vw == 0 || vh == 0 {
        // Wholly outside `img` (a stale-size snapshot of a grown image): all zero.
        return out;
    }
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

/// [`visible_eq`] of `fresh` against stored tile `t`, decoding `t` only when the hashes can't
/// decide: equal hashes mean equal tiles, and different hashes mean different visible pixels
/// unless part of the tile is hidden at `w × h`.
fn shows_same(fresh: &[u8], t: &Tile, tx: u16, ty: u16, w: u32, h: u32) -> bool {
    if hash16(fresh) == t.hash {
        return true;
    }
    let whole = w.saturating_sub(tx as u32 * TILE) >= TILE && h.saturating_sub(ty as u32 * TILE) >= TILE;
    !whole && visible_eq(fresh, &t.px(), tx, ty, w, h)
}

/// `base` with the region of tile `(tx, ty)` visible at `w × h` replaced by `over`'s.
fn overlay(base: &[u8], over: &[u8], tx: u16, ty: u16, w: u32, h: u32) -> Vec<u8> {
    let mut out = base.to_vec();
    let vw = TILE.min(w.saturating_sub(tx as u32 * TILE));
    let vh = TILE.min(h.saturating_sub(ty as u32 * TILE));
    for row in 0..vh {
        let start = (row * TILE * 4) as usize;
        let end = start + (vw * 4) as usize;
        out[start..end].copy_from_slice(&over[start..end]);
    }
    out
}

fn push_capped<T: PartialEq>(list: &mut Vec<T>, item: T) {
    if !list.contains(&item) {
        list.push(item);
        if list.len() > SUPERSEDED_CAP {
            list.remove(0);
        }
    }
}

/// A 16-byte key for an encoded state advertisement (dedupes answers to repeated adverts).
pub fn sv_key(sv: &[u8]) -> [u8; 16] {
    hash16(sv)
}

/// Postcard-encode patches of `tiles` (each `(tx, ty, version, png)`), splitting so each
/// carries at most about [`PATCH_BUDGET`] tile bytes; every patch carries `dims` (so each is
/// self-describing). One dims-only patch if there are no tiles but `dims`; none if neither.
fn encode_patches<'a>(
    clock: u64,
    dims: Option<(u32, u32, u64)>,
    tiles: impl Iterator<Item = (u16, u16, u64, &'a [u8])>,
    budget: usize,
) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut batch: Vec<(u16, u16, u64, Vec<u8>)> = Vec::new();
    let mut size = 0usize;
    for (tx, ty, v, png) in tiles {
        if !batch.is_empty() && size + png.len() > budget {
            out.push(postcard::to_allocvec(&Patch { clock, dims, tiles: std::mem::take(&mut batch) }).unwrap_or_default());
            size = 0;
        }
        size += png.len();
        batch.push((tx, ty, v, png.to_vec()));
    }
    if !batch.is_empty() || (out.is_empty() && dims.is_some()) {
        out.push(postcard::to_allocvec(&Patch { clock, dims, tiles: batch }).unwrap_or_default());
    }
    out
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

    /// True if this image has a size and a tile for every cell of its grid — a state that
    /// renders without holes. A local observe always yields a complete image; a merged
    /// partial patch (a push carrying only changed tiles) may not.
    pub fn is_complete(&self) -> bool {
        let Some(d) = &self.dims else { return false };
        let (gx, gy) = grid(d.w, d.h);
        (0..gx).all(|tx| (0..gy).all(|ty| self.tiles.contains_key(&(tx, ty))))
    }

    /// True if this image holds no state at all (no size, no tiles).
    pub fn is_blank(&self) -> bool {
        self.dims.is_none() && self.tiles.is_empty()
    }

    /// The Lamport clock: the highest version this replica has assigned or
    /// adopted.
    pub fn clock(&self) -> u64 {
        self.clock
    }

    /// The highest version any of this image's dims/tiles carries (0 when blank).
    pub fn max_version(&self) -> u64 {
        let d = self.dims.as_ref().map_or(0, |d| d.version);
        self.tiles.values().map(|t| t.version).fold(d, u64::max)
    }

    /// Raise the clock to at least `floor` (capped at [`MAX_VERSION`]), without creating a
    /// version (used when resurrecting a path that was tombstoned at a higher version).
    pub fn raise_clock(&mut self, floor: u64) {
        self.clock = self.clock.max(floor.min(MAX_VERSION));
    }

    fn next_version(&self) -> u64 {
        self.clock.saturating_add(1).min(MAX_VERSION)
    }

    fn invalidate(&mut self) {
        self.fp_cache = OnceCell::new();
        self.png_cache = OnceCell::new();
    }

    /// Feed the current file bytes in after a local edit (see [`observe_detailed`]). Returns
    /// whether anything changed.
    ///
    /// [`observe_detailed`]: Self::observe_detailed
    pub fn observe(&mut self, bytes: &[u8]) -> bool {
        self.observe_detailed(bytes).changed
    }

    /// Feed the current file bytes in after a local edit. Decodes `bytes`, diffs every tile
    /// (and the size) against what's stored, and bumps the changed ones to a fresh local
    /// version; a grid cell with no stored tile is always stamped, so an observed image is
    /// [complete](Self::is_complete). A tile (or size) equal to a value a peer's merge already
    /// replaced is a stale copy, not an edit: it is skipped and reported as `stale`.
    pub fn observe_detailed(&mut self, bytes: &[u8]) -> Observed {
        let mut out = Observed::default();
        if bytes.is_empty() {
            out.undecodable = true;
            return out;
        }
        let Some(img) = decode_rgba(bytes) else {
            out.undecodable = true;
            return out;
        };
        let v = self.next_version();

        // The size: a new one is an edit unless a merge already replaced exactly it.
        let mut size = (img.w, img.h);
        match &mut self.dims {
            Some(d) if d.w == img.w && d.h == img.h => {}
            Some(d) if d.superseded.contains(&(img.w, img.h)) => {
                out.stale = true;
                size = (d.w, d.h);
            }
            Some(d) => {
                d.superseded.retain(|s| *s != (img.w, img.h));
                *d = Dims { w: img.w, h: img.h, version: v, superseded: std::mem::take(&mut d.superseded) };
                self.dims_dirty = true;
                out.changed = true;
            }
            None => {
                self.dims = Some(Dims { w: img.w, h: img.h, version: v, superseded: Vec::new() });
                self.dims_dirty = true;
                out.changed = true;
            }
        }
        // Compare over the region both the kept size and the snapshot cover.
        let (cw, ch) = (size.0.min(img.w), size.1.min(img.h));
        let kept_size = size != (img.w, img.h);

        let (gx, gy) = grid(size.0, size.1);
        for tx in 0..gx {
            for ty in 0..gy {
                let fresh = extract_tile(&img, tx, ty);
                match self.tiles.get(&(tx, ty)) {
                    // A stale-size snapshot doesn't speak for a cell it doesn't cover (a peer's
                    // grow whose tiles haven't all arrived yet): never stamp a hole there.
                    None if kept_size => {}
                    None => {
                        self.tiles.insert((tx, ty), Tile::new(v, &fresh, Vec::new()));
                        self.dirty.insert((tx, ty));
                        out.changed = true;
                    }
                    Some(t) if shows_same(&fresh, t, tx, ty, cw, ch) => {}
                    Some(t) => {
                        // A stale-size snapshot only speaks for the region it covers.
                        let px = if kept_size { overlay(&t.px(), &fresh, tx, ty, cw, ch) } else { fresh };
                        if t.superseded.contains(&hash16(&px)) {
                            out.stale = true;
                            continue;
                        }
                        // An accepted local edit moves past every superseded value: from now on,
                        // going back to one of them is a real edit too.
                        self.tiles.insert((tx, ty), Tile::new(v, &px, Vec::new()));
                        self.dirty.insert((tx, ty));
                        out.changed = true;
                    }
                }
            }
        }

        if out.changed {
            self.clock = v;
            self.invalidate();
        }
        out
    }

    /// Stamp every visible tile and the size with a fresh version (same pixels), marking them
    /// all dirty — a revival re-asserts the image as a new write, so peers that judge a
    /// tombstone by version alone accept it.
    pub fn restamp(&mut self) {
        let Some(d) = self.dims.as_mut() else { return };
        let v = self.clock.saturating_add(1).min(MAX_VERSION);
        d.version = v;
        let (gx, gy) = grid(d.w, d.h);
        self.dims_dirty = true;
        for tx in 0..gx {
            for ty in 0..gy {
                if let Some(t) = self.tiles.get_mut(&(tx, ty)) {
                    t.version = v;
                    self.dirty.insert((tx, ty));
                }
            }
        }
        self.clock = v;
    }

    fn dims_entry(&self) -> Option<(u32, u32, u64)> {
        self.dims.as_ref().map(|d| (d.w, d.h, d.version))
    }

    /// Everything changed since the last `take_push` (the eager push
    /// watermark): a postcard `Patch` with the dirty dims (if any) and the
    /// dirty tiles. `None`, and the dirty flags untouched, if nothing changed.
    pub fn take_push(&mut self) -> Option<Vec<u8>> {
        let mut v = self.take_pushes_within(usize::MAX);
        v.pop()
    }

    /// [`take_push`](Self::take_push), split into patches of about [`PATCH_BUDGET`] tile
    /// bytes each (every one carrying the dirty dims). Empty if nothing changed.
    pub fn take_pushes(&mut self) -> Vec<Vec<u8>> {
        self.take_pushes_within(PATCH_BUDGET)
    }

    fn take_pushes_within(&mut self, budget: usize) -> Vec<Vec<u8>> {
        if !self.dims_dirty && self.dirty.is_empty() {
            return Vec::new();
        }
        let dims = if self.dims_dirty { self.dims_entry() } else { None };
        let tiles = self
            .dirty
            .iter()
            .filter_map(|k| self.tiles.get(k).map(|t| (k.0, k.1, t.version, t.png.as_slice())));
        let out = encode_patches(self.clock, dims, tiles, budget);
        self.dirty.clear();
        self.dims_dirty = false;
        out
    }

    /// Every tile plus the current dims, as one postcard `Patch` — a full
    /// catch-up for a fresh joiner. `None` if there's no state at all.
    pub fn full_patch(&self) -> Option<Vec<u8>> {
        let mut v = self.full_patches_within(usize::MAX);
        v.pop()
    }

    /// [`full_patch`](Self::full_patch), split into patches of about [`PATCH_BUDGET`] tile
    /// bytes each, every one carrying the dims. Empty if there's no state at all.
    pub fn full_patches(&self) -> Vec<Vec<u8>> {
        self.full_patches_within(PATCH_BUDGET)
    }

    fn full_patches_within(&self, budget: usize) -> Vec<Vec<u8>> {
        if self.is_blank() {
            return Vec::new();
        }
        let tiles = self.tiles.iter().map(|(&(tx, ty), t)| (tx, ty, t.version, t.png.as_slice()));
        encode_patches(self.clock, self.dims_entry(), tiles, budget)
    }

    /// The durable record payload: the full state (an empty image keeps just its clock),
    /// plus the local `superseded` lists.
    pub fn encode_state(&self) -> Vec<u8> {
        let tiles =
            self.tiles.iter().map(|(&(tx, ty), t)| (tx, ty, t.version, t.png.clone())).collect();
        let superseded = self
            .tiles
            .iter()
            .filter(|(_, t)| !t.superseded.is_empty())
            .map(|(&(tx, ty), t)| (tx, ty, t.superseded.clone()))
            .collect();
        let state = State {
            patch: Patch { clock: self.clock, dims: self.dims_entry(), tiles },
            superseded,
            dims_superseded: self.dims.as_ref().map(|d| d.superseded.clone()).unwrap_or_default(),
        };
        postcard::to_allocvec(&state).unwrap_or_default()
    }

    /// Rebuild a `TileImage` from `encode_state`'s bytes. `None` only if
    /// postcard parsing fails — an empty-but-valid state gives an empty image.
    pub fn decode_state(bytes: &[u8]) -> Option<TileImage> {
        let state: State = postcard::from_bytes(bytes).ok()?;
        let mut img = TileImage::new();
        img.apply_patch(state.patch, true);
        for (tx, ty, sup) in state.superseded {
            if let Some(t) = img.tiles.get_mut(&(tx, ty)) {
                t.superseded = sup.into_iter().take(SUPERSEDED_CAP).collect();
            }
        }
        if let Some(d) = img.dims.as_mut() {
            d.superseded = state.dims_superseded.into_iter().take(SUPERSEDED_CAP).collect();
        }
        Some(img)
    }

    /// This replica's state-vector reply (`Grid`): every stamp held, for the
    /// peer to diff against.
    pub fn sv(&self) -> Vec<u8> {
        postcard::to_allocvec(&ImageSv::Grid(self.advert())).unwrap_or_default()
    }

    /// [`sv`](Self::sv) addressed to the peer whose agent id is `to`, from agent `from`
    /// ([`ImageSv::GridTo`]).
    pub fn sv_grid_to(&self, to: &str, from: &str) -> Vec<u8> {
        postcard::to_allocvec(&ImageSv::GridTo { advert: self.advert(), to: to.to_string(), from: from.to_string() })
            .unwrap_or_default()
    }

    /// This replica's cheap state-vector reply (`Digest`): one hash over the
    /// whole advert.
    pub fn sv_digest(&self) -> Vec<u8> {
        postcard::to_allocvec(&ImageSv::Digest(self.digest())).unwrap_or_default()
    }

    /// [`sv_digest`](Self::sv_digest) naming its sender `from` ([`ImageSv::DigestFrom`]).
    pub fn sv_digest_from(&self, from: &str) -> Vec<u8> {
        postcard::to_allocvec(&ImageSv::DigestFrom { digest: self.digest(), from: from.to_string() })
            .unwrap_or_default()
    }

    /// Parse a state-vector reply off the wire. `None` on malformed bytes.
    pub fn parse_sv(bytes: &[u8]) -> Option<ImageSv> {
        postcard::from_bytes(bytes).ok()
    }

    /// The `Advert` this replica holds: a `BTreeMap`-ordered list of every
    /// dims/tile stamp.
    fn advert(&self) -> Advert {
        let dims = self.dims.as_ref().map(|d| (d.version, dims_hash(d.w, d.h)));
        let tiles = self.tiles.iter().map(|(&(tx, ty), t)| (tx, ty, t.version, t.hash)).collect();
        Advert { dims, tiles }
    }

    /// `hash16` over the postcard-encoded advert — the `Digest` payload.
    pub fn digest(&self) -> [u8; 16] {
        hash16(&postcard::to_allocvec(&self.advert()).unwrap_or_default())
    }

    /// What this replica has that `theirs` lacks or is stale on: dims/tiles whose stamp here
    /// beats theirs (or `ABSENT`).
    fn ahead_of(&self, theirs: Advert) -> (Option<AheadDims>, Vec<AheadTile<'_>>) {
        let their_dims = theirs.dims.unwrap_or(ABSENT);
        let dims = match &self.dims {
            Some(d) if d.stamp() > their_dims => Some((d.w, d.h, d.version)),
            _ => None,
        };
        let their_tiles: BTreeMap<(u16, u16), Stamp> =
            theirs.tiles.into_iter().map(|(tx, ty, v, h)| ((tx, ty), (v, h))).collect();
        let tiles = self
            .tiles
            .iter()
            .filter(|(k, t)| t.stamp() > *their_tiles.get(k).unwrap_or(&ABSENT))
            .map(|(&(tx, ty), t)| (tx, ty, t.version, t.png.as_slice()))
            .collect();
        (dims, tiles)
    }

    fn grid_of(sv: &[u8]) -> Option<Advert> {
        match Self::parse_sv(sv)? {
            ImageSv::Grid(a) | ImageSv::GridTo { advert: a, .. } => Some(a),
            ImageSv::Digest(_) | ImageSv::DigestFrom { .. } => None,
        }
    }

    /// What this replica has that `sv` (a peer's state-vector reply) lacks or
    /// is stale on, as one patch. `Grid`/`GridTo`: dims/tiles whose stamp here beats theirs
    /// (or `ABSENT`, if they don't hold the path at all). A digest, or malformed bytes:
    /// `None` — a digest mismatch alone can't say what to send. The dims ride along whenever
    /// any tile does, so every delta is self-describing.
    pub fn delta_since(&self, sv: &[u8]) -> Option<Vec<u8>> {
        self.deltas_since_within(sv, usize::MAX).pop()
    }

    /// [`delta_since`](Self::delta_since), split into patches of about [`PATCH_BUDGET`] tile
    /// bytes each. Empty when nothing is ahead.
    pub fn deltas_since(&self, sv: &[u8]) -> Vec<Vec<u8>> {
        self.deltas_since_within(sv, PATCH_BUDGET)
    }

    fn deltas_since_within(&self, sv: &[u8], budget: usize) -> Vec<Vec<u8>> {
        let Some(theirs) = Self::grid_of(sv) else { return Vec::new() };
        let (dims, tiles) = self.ahead_of(theirs);
        if dims.is_none() && tiles.is_empty() {
            return Vec::new();
        }
        let dims = dims.or_else(|| self.dims_entry());
        encode_patches(self.clock, dims, tiles.into_iter(), budget)
    }

    /// Apply an incoming patch's winning dims/tiles and raise the clock, but never touch
    /// `dirty`. Every entry is validated (range, `1 ..= MAX_VERSION`, a tile decoding to
    /// exactly 64×64) BEFORE its version may raise the clock, so a junk entry can't poison
    /// it. `trust_clock` (a durable state we wrote ourselves) also adopts the patch's clock.
    fn apply_patch(&mut self, patch: Patch, trust_clock: bool) -> bool {
        let mut changed = false;
        let mut new_clock = self.clock;
        if trust_clock {
            new_clock = new_clock.max(patch.clock.min(MAX_VERSION));
        }
        let valid_version = |v: u64| (1..=MAX_VERSION).contains(&v);

        if let Some((w, h, version)) = patch.dims {
            let in_range = (1..=MAX_SIDE).contains(&w)
                && (1..=MAX_SIDE).contains(&h)
                && w as u64 * h as u64 <= MAX_PIXELS
                && valid_version(version);
            if in_range {
                new_clock = new_clock.max(version);
                let incoming = (version, dims_hash(w, h));
                let current = self.dims.as_ref().map_or(ABSENT, |d| d.stamp());
                if incoming > current {
                    let mut superseded = self.dims.as_ref().map(|d| d.superseded.clone()).unwrap_or_default();
                    if let Some(d) = &self.dims {
                        if (d.w, d.h) != (w, h) {
                            push_capped(&mut superseded, (d.w, d.h));
                        }
                    }
                    superseded.retain(|s| *s != (w, h));
                    self.dims = Some(Dims { w, h, version, superseded });
                    changed = true;
                }
            }
        }

        for (tx, ty, version, bytes) in patch.tiles {
            if tx >= MAX_TILE_COORD || ty >= MAX_TILE_COORD || !valid_version(version) {
                continue;
            }
            let Some(px) = decode_tile(&bytes) else {
                continue;
            };
            new_clock = new_clock.max(version);
            let hash = hash16(&px);
            let current = self.tiles.get(&(tx, ty));
            if (version, hash) > current.map_or(ABSENT, |t| t.stamp()) {
                let mut superseded = current.map(|t| t.superseded.clone()).unwrap_or_default();
                if let Some(t) = current {
                    if t.hash != hash {
                        push_capped(&mut superseded, t.hash);
                    }
                }
                superseded.retain(|h| *h != hash);
                // A durable state's tile bytes are our own canonical encoding (they just decoded as
                // a tile): keep them rather than re-encode every tile of every image at startup.
                let png = if trust_clock { bytes } else { encode_rgba(TILE, TILE, &px) };
                self.tiles.insert((tx, ty), Tile { version, hash, png, superseded });
                changed = true;
            }
        }

        self.clock = new_clock;
        if changed {
            self.invalidate();
        }
        changed
    }

    /// Merge another image's state into this one (each dims/tile register adopts the higher
    /// stamp), without re-encoding or re-decoding any tile. Returns whether anything changed.
    pub fn merge_image(&mut self, other: &TileImage) -> bool {
        let mut changed = false;
        if let Some(od) = &other.dims {
            if od.stamp() > self.dims.as_ref().map_or(ABSENT, |d| d.stamp()) {
                let mut superseded = self.dims.as_ref().map(|d| d.superseded.clone()).unwrap_or_default();
                if let Some(d) = &self.dims {
                    if (d.w, d.h) != (od.w, od.h) {
                        push_capped(&mut superseded, (d.w, d.h));
                    }
                }
                superseded.retain(|s| *s != (od.w, od.h));
                self.dims = Some(Dims { w: od.w, h: od.h, version: od.version, superseded });
                changed = true;
            }
        }
        for (k, t) in &other.tiles {
            let current = self.tiles.get(k);
            if t.stamp() > current.map_or(ABSENT, |c| c.stamp()) {
                let mut superseded = current.map(|c| c.superseded.clone()).unwrap_or_default();
                if let Some(c) = current {
                    if c.hash != t.hash {
                        push_capped(&mut superseded, c.hash);
                    }
                }
                superseded.retain(|h| *h != t.hash);
                self.tiles.insert(*k, Tile { superseded, ..t.clone() });
                changed = true;
            }
        }
        self.clock = self.clock.max(other.clock).max(other.max_version()).min(MAX_VERSION);
        if changed {
            self.invalidate();
        }
        changed
    }

    /// Whether `bytes` parse as a patch (no tile is decoded).
    pub fn is_patch(bytes: &[u8]) -> bool {
        postcard::from_bytes::<Patch>(bytes).is_ok()
    }

    /// Merge a peer's patch (from `take_push`, `full_patch` or
    /// `delta_since`). Adopts each dims/tile update that beats what's
    /// currently stored (by LWW stamp), rejects out-of-range or undecodable
    /// entries, and raises the clock. Returns whether anything was adopted.
    /// `false` on malformed bytes.
    pub fn merge(&mut self, patch: &[u8]) -> bool {
        match postcard::from_bytes::<Patch>(patch) {
            Ok(p) => self.apply_patch(p, false),
            Err(_) => false,
        }
    }

    /// The highest dims/tile version a patch carries (0 if none, or malformed).
    pub fn patch_max_version(patch: &[u8]) -> u64 {
        let Ok(p) = postcard::from_bytes::<Patch>(patch) else { return 0 };
        let d = p.dims.map_or(0, |d| d.2);
        p.tiles.iter().map(|t| t.2).fold(d, u64::max)
    }

    /// True if every dims/tile stamp `self` holds is ≤ `other`'s matching
    /// stamp (`ABSENT` counts as smallest) — i.e. `other` has fully caught up
    /// with (or passed) everything `self` knows.
    pub fn dominated_by(&self, other: &TileImage) -> bool {
        let self_dims = self.dims.as_ref().map_or(ABSENT, |d| d.stamp());
        let other_dims = other.dims.as_ref().map_or(ABSENT, |d| d.stamp());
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
        let d = self.dims.as_ref()?;
        let mut px = vec![0u8; (d.w as u64 * d.h as u64 * 4) as usize];
        let (gx, gy) = grid(d.w, d.h);
        for tx in 0..gx {
            for ty in 0..gy {
                let Some(tile) = self.tiles.get(&(tx, ty)) else {
                    continue;
                };
                let tile_px = tile.px();
                let x0 = tx as u32 * TILE;
                let y0 = ty as u32 * TILE;
                let vw = TILE.min(d.w - x0);
                let vh = TILE.min(d.h - y0);
                for row in 0..vh {
                    let dst_start = (((y0 + row) * d.w + x0) * 4) as usize;
                    let dst_end = dst_start + (vw * 4) as usize;
                    let src_start = (row * TILE * 4) as usize;
                    let src_end = src_start + (vw * 4) as usize;
                    px[dst_start..dst_end].copy_from_slice(&tile_px[src_start..src_end]);
                }
            }
        }
        Some(Rgba { w: d.w, h: d.h, px })
    }

    /// The current state as canonical PNG bytes (`encode_rgba` of `pixels`),
    /// or an empty `Vec` if there's no size register yet. Cached until the next change.
    pub fn materialize(&self) -> Vec<u8> {
        self.materialized().to_vec()
    }

    /// [`materialize`](Self::materialize), borrowed from the cache.
    pub fn materialized(&self) -> &[u8] {
        self.png_cache.get_or_init(|| self.pixels().map(|r| encode_rgba(r.w, r.h, &r.px)).unwrap_or_default())
    }

    /// A pixel-content hash independent of the PNG encoder: `blake3(b"")`
    /// when empty, else `blake3("riftpipe/image/v1\0" ‖ w.le ‖ h.le ‖ RGBA)`. Cached until
    /// the next change.
    pub fn fingerprint(&self) -> [u8; 32] {
        *self.fp_cache.get_or_init(|| match self.pixels() {
            None => *blake3::hash(b"").as_bytes(),
            Some(r) => {
                let mut h = blake3::Hasher::new();
                h.update(b"riftpipe/image/v1\0");
                h.update(&r.w.to_le_bytes());
                h.update(&r.h.to_le_bytes());
                h.update(&r.px);
                *h.finalize().as_bytes()
            }
        })
    }
}

pub struct ImageSyncer {
    img: TileImage,
    /// The file on disk is currently not a decodable PNG: it isn't synced, and merges don't
    /// overwrite it until a decodable version is observed again.
    undecodable: bool,
}

impl ImageSyncer {
    pub fn new(_name: &str) -> Self {
        Self { img: TileImage::new(), undecodable: false }
    }

    /// Whether the most recently observed non-empty snapshot failed PNG decoding.
    /// Callers with a stderr/log channel use transitions of this flag to warn once.
    pub fn is_undecodable(&self) -> bool {
        self.undecodable
    }
}

impl crate::file_types::strategy::SyncStrategy for ImageSyncer {
    fn kind(&self) -> crate::file_types::strategy::Kind {
        crate::file_types::strategy::Kind::Image
    }

    fn observe(&mut self, current: &[u8]) -> bool {
        let obs = self.img.observe_detailed(current);
        self.undecodable = obs.undecodable && !current.is_empty();
        obs.changed
    }

    fn push_delta(&mut self) -> Option<Vec<u8>> {
        self.img.take_push()
    }

    fn state_vector(&self) -> Vec<u8> {
        self.img.sv()
    }

    fn delta_since(&self, theirs: &[u8]) -> Option<Vec<u8>> {
        self.img.delta_since(theirs)
    }

    /// Merged bytes to write only when the pixels changed, the image is complete (a partial
    /// patch never writes a picture with holes) and the file on disk isn't an undecodable one
    /// the user saved (kept until they save a decodable PNG again).
    fn merge(&mut self, delta: &[u8]) -> Option<Vec<u8>> {
        let before = self.img.fingerprint();
        let merged = self.img.merge(delta);
        (merged && self.img.fingerprint() != before && self.img.is_complete() && !self.undecodable)
            .then(|| self.img.materialize())
    }

    fn fingerprint(&self) -> [u8; 32] {
        self.img.fingerprint()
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
        let px: Vec<u8> = (0..(w * h * 4)).map(|i| (i % 256) as u8).collect();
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

        let edits = [(RED, (0, 0, 64, 64)), (BLUE, (64, 0, 128, 64)), ([1, 2, 3, 255], (0, 64, 64, 128))];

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

        let tile_bytes = encode_rgba(TILE, TILE, &vec![0u8; TILE_BYTES]);
        let bad_coord = Patch { clock: 1, dims: None, tiles: vec![(300, 0, 1, tile_bytes)] };
        assert!(!img.merge(&postcard::to_allocvec(&bad_coord).unwrap()));
        assert!(img.tiles.is_empty());

        let bad_dims_zero = Patch { clock: 1, dims: Some((0, 10, 1)), tiles: vec![] };
        assert!(!img.merge(&postcard::to_allocvec(&bad_dims_zero).unwrap()));
        let bad_dims_huge = Patch { clock: 1, dims: Some((20_000, 10, 1)), tiles: vec![] };
        assert!(!img.merge(&postcard::to_allocvec(&bad_dims_huge).unwrap()));
        assert!(img.dims.is_none());
    }

    /// The `ImageSv` wire tag is pinned: `Digest` = 0, `Grid` = 1, `DigestFrom` = 2,
    /// `GridTo` = 3.
    #[test]
    fn sv_variants_are_pinned() {
        let digest = postcard::to_allocvec(&ImageSv::Digest([0; 16])).unwrap();
        assert_eq!(digest[0], 0);
        let grid = postcard::to_allocvec(&ImageSv::Grid(Advert::default())).unwrap();
        assert_eq!(grid[0], 1);
        let from = postcard::to_allocvec(&ImageSv::DigestFrom { digest: [0; 16], from: "a".into() }).unwrap();
        assert_eq!(from[0], 2);
        let to = ImageSv::GridTo { advert: Advert::default(), to: "b".into(), from: "a".into() };
        assert_eq!(postcard::to_allocvec(&to).unwrap()[0], 3);
    }

    /// The canonical encoder's exact output is pinned: native and wasm builds (separate
    /// lockfiles) must keep writing identical merged files.
    #[test]
    fn canonical_encoding_golden_bytes() {
        let px: Vec<u8> = (0..4 * 2 * 4).map(|i| (i * 37 % 256) as u8).collect();
        let bytes = encode_rgba(4, 2, &px);
        assert_eq!(blake3::hash(&bytes).to_hex().as_str(), "c4baf0debaaaa688addc2da0cc5916d3146f4d1762bf985851fa93823ddde9f8");
    }

    /// A tile entry whose header claims a huge size is refused from the header alone (no
    /// pixel buffer), and — like every invalid entry — never raises the clock.
    #[test]
    fn tile_entry_with_a_huge_header_is_rejected_without_touching_the_clock() {
        let big = {
            let mut out = Vec::new();
            {
                let mut enc = png::Encoder::new(&mut out, 16_384, 1024);
                enc.set_color(png::ColorType::Grayscale);
                enc.set_depth(png::BitDepth::Eight);
                let mut w = enc.write_header().unwrap();
                w.write_image_data(&vec![0u8; 16_384 * 1024]).unwrap();
                w.finish().unwrap();
            }
            out
        };
        assert!(decode_tile(&big).is_none());
        let mut img = TileImage::new();
        let p = Patch { clock: 0, dims: None, tiles: vec![(0, 0, 5, big)] };
        assert!(!img.merge(&postcard::to_allocvec(&p).unwrap()));
        assert_eq!(img.clock(), 0, "an invalid entry can't raise the clock");
    }

    /// Versions near `u64::MAX` are rejected, a patch's own clock is not trusted, and the
    /// clock never overflows: the image keeps accepting edits.
    #[test]
    fn hostile_versions_cannot_poison_the_clock() {
        let tile = encode_rgba(TILE, TILE, &vec![9u8; TILE_BYTES]);
        let mut img = TileImage::new();
        let p = Patch { clock: u64::MAX, dims: Some((64, 64, u64::MAX)), tiles: vec![(0, 0, u64::MAX, tile.clone())] };
        assert!(!img.merge(&postcard::to_allocvec(&p).unwrap()));
        assert_eq!(img.clock(), 0);
        img.raise_clock(u64::MAX);
        assert_eq!(img.clock(), MAX_VERSION, "raise_clock is capped");
        let base = solid(64, 64, WHITE);
        assert!(img.observe(&encode_rgba(64, 64, &base.px)), "observe at the cap doesn't overflow");
        assert_eq!(img.clock(), MAX_VERSION);
    }

    /// Every grid cell gets a tile on observe — even a fully transparent one — so an observed
    /// image is complete, and a partial patch is not.
    #[test]
    fn observed_images_are_complete_and_partial_patches_are_not() {
        let mut img = TileImage::new();
        let clear = Rgba { w: 128, h: 64, px: vec![0u8; 128 * 64 * 4] };
        assert!(img.observe(&encode_rgba(clear.w, clear.h, &clear.px)));
        assert!(img.is_complete());
        img.take_push();
        let mut edited = clear.clone();
        fill(&mut edited, 0, 0, 1, 1, RED);
        img.observe(&encode_rgba(edited.w, edited.h, &edited.px));
        let push = img.take_push().unwrap();
        let mut other = TileImage::new();
        other.merge(&push);
        assert!(!other.is_complete(), "one tile and no size");
        assert!(other.merge(&img.full_patch().unwrap()));
        assert!(other.is_complete());
    }

    /// A stale snapshot — an older copy re-uploaded after a peer's edit merged — keeps the
    /// merged tiles (reported `stale`, so the caller writes the merge back) while a genuine
    /// edit in the same snapshot still lands.
    #[test]
    fn stale_snapshot_keeps_merged_tiles() {
        let base = solid(128, 128, WHITE);
        let base_png = encode_rgba(base.w, base.h, &base.px);
        let (mut a, mut b) = (TileImage::new(), TileImage::new());
        a.observe(&base_png);
        b.merge(&a.full_patch().unwrap());
        let mut red = base.clone();
        fill(&mut red, 0, 0, 64, 64, RED);
        b.observe(&encode_rgba(red.w, red.h, &red.px));
        assert!(a.merge(&b.take_push().unwrap()));

        // A re-uploads its old copy with one new edit (tile (1,1) blue).
        let mut stale = base.clone();
        fill(&mut stale, 64, 64, 128, 128, BLUE);
        let obs = a.observe_detailed(&encode_rgba(stale.w, stale.h, &stale.px));
        assert!(obs.changed && obs.stale);
        let p = a.pixels().unwrap();
        assert_eq!(px(&p, 10, 10), RED, "the merged tile survives the stale copy");
        assert_eq!(px(&p, 70, 70), BLUE, "the genuine edit lands");
        // Re-uploading that same stale copy changes nothing more.
        let stale_png = encode_rgba(stale.w, stale.h, &stale.px);
        let obs = a.observe_detailed(&stale_png);
        assert!(!obs.changed && obs.stale);
        // The judgement survives a restart.
        let mut back = TileImage::decode_state(&a.encode_state()).unwrap();
        assert!(!back.observe(&stale_png));
        // Reverting one's OWN edit is an edit (only merged-over values count as stale).
        assert!(a.observe(&base_png));
        assert_eq!(px(&a.pixels().unwrap(), 70, 70), WHITE);
        assert_eq!(px(&a.pixels().unwrap(), 10, 10), RED);
    }

    /// A big image's catch-up splits into patches under the budget, each carrying the size,
    /// and they reassemble to the same image in any order.
    #[test]
    fn full_patches_split_under_the_budget() {
        let mut x: u32 = 0x9e37_79b9;
        let mut noise = Rgba { w: 1024, h: 1024, px: vec![0u8; 1024 * 1024 * 4] };
        for b in noise.px.iter_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *b = x as u8;
        }
        let mut a = TileImage::new();
        a.observe(&encode_rgba(noise.w, noise.h, &noise.px));
        let patches = a.full_patches();
        assert!(patches.len() >= 4, "{} patches", patches.len());
        for p in &patches {
            assert!(p.len() <= PATCH_BUDGET + 64 * 1024, "patch of {} bytes", p.len());
            let parsed: Patch = postcard::from_bytes(p).unwrap();
            assert_eq!(parsed.dims.map(|d| (d.0, d.1)), Some((1024, 1024)));
        }
        let mut b = TileImage::new();
        for p in patches.iter().rev() {
            b.merge(p);
        }
        assert!(b.is_complete());
        assert_eq!(a.fingerprint(), b.fingerprint());
        // A Grid pull from scratch splits the same way.
        assert_eq!(a.deltas_since(&TileImage::new().sv()).len(), patches.len());
    }

    /// Re-stamping keeps the pixels and lifts every visible tile above the old clock.
    #[test]
    fn restamp_reasserts_every_tile_as_a_new_write() {
        let mut a = TileImage::new();
        let base = solid(128, 64, WHITE);
        a.observe(&encode_rgba(base.w, base.h, &base.px));
        let fp = a.fingerprint();
        let before = a.clock();
        a.restamp();
        assert_eq!(a.fingerprint(), fp);
        assert_eq!(a.max_version(), before + 1);
        let push = a.take_push().unwrap();
        assert_eq!(TileImage::patch_max_version(&push), before + 1);
        let parsed: Patch = postcard::from_bytes(&push).unwrap();
        assert_eq!(parsed.tiles.len(), 2);
    }

    /// After a peer grows the image, a snapshot at the old size (the user's file, not yet
    /// rewritten) neither panics on the cells outside it nor stamps them as holes.
    #[test]
    fn stale_size_snapshot_of_a_grown_image_stamps_nothing_outside() {
        let base = solid(64, 128, WHITE);
        let base_png = encode_rgba(base.w, base.h, &base.px);
        let (mut a, mut b) = (TileImage::new(), TileImage::new());
        a.observe(&base_png);
        a.take_push();
        b.merge(&a.full_patch().unwrap());
        b.observe(&encode_rgba(192, 192, &solid(192, 192, BLUE).px));
        let grow = b.take_push().unwrap();
        let mut parsed: Patch = postcard::from_bytes(&grow).unwrap();
        parsed.tiles.retain(|t| (t.0, t.1) == (0, 0)); // only one tile has arrived
        assert!(a.merge(&postcard::to_allocvec(&parsed).unwrap()));
        assert!(!a.is_complete());
        let obs = a.observe_detailed(&base_png);
        assert!(!obs.changed, "no hole is stamped");
        assert!(obs.stale);
        assert!(a.take_push().is_none());
    }

    /// Accepting a local edit of a tile clears its superseded values: the tile can then be set
    /// back to any value, including one a peer's merge once replaced.
    #[test]
    fn an_accepted_local_edit_clears_superseded_values() {
        let base = solid(64, 64, WHITE);
        let base_png = encode_rgba(base.w, base.h, &base.px);
        let (mut a, mut b) = (TileImage::new(), TileImage::new());
        a.observe(&base_png);
        b.merge(&a.full_patch().unwrap());
        b.observe(&encode_rgba(64, 64, &solid(64, 64, RED).px));
        a.merge(&b.take_push().unwrap());
        assert!(!a.observe(&base_png), "white was merged over: a stale copy");
        assert!(a.observe(&encode_rgba(64, 64, &solid(64, 64, BLUE).px)), "a real edit");
        assert!(a.observe(&base_png), "back to white is now a real edit too");
        assert_eq!(px(&a.pixels().unwrap(), 0, 0), WHITE);
    }

    #[test]
    fn image_syncer_two_syncers_merge_different_tiles() {
        use crate::file_types::strategy::SyncStrategy;
        fn reconcile(a: &mut ImageSyncer, b: &mut ImageSyncer) {
            for _ in 0..2 {
                if let Some(d) = a.delta_since(&b.state_vector()) {
                    b.merge(&d);
                }
                if let Some(d) = b.delta_since(&a.state_vector()) {
                    a.merge(&d);
                }
            }
        }
        fn solid_png(w: u32, h: u32, c: [u8; 4]) -> Vec<u8> {
            let r = solid(w, h, c);
            encode_rgba(r.w, r.h, &r.px)
        }
        fn solid_with_tile(w: u32, h: u32, base: [u8; 4], (x0, y0, x1, y1): (u32, u32, u32, u32), c: [u8; 4]) -> Vec<u8> {
            let mut r = solid(w, h, base);
            for y in y0..y1 {
                for x in x0..x1 {
                    let idx = (((y * w) + x) * 4) as usize;
                    r.px[idx..idx + 4].copy_from_slice(&c);
                }
            }
            encode_rgba(r.w, r.h, &r.px)
        }
        let mut a = ImageSyncer::new("pic.png");
        let mut b = ImageSyncer::new("pic.png");
        let base = solid_png(128, 128, WHITE);
        a.observe(&base);
        b.observe(&base);
        reconcile(&mut a, &mut b);

        a.observe(&solid_with_tile(128, 128, WHITE, (0, 0, 64, 64), RED));
        b.observe(&solid_with_tile(128, 128, WHITE, (64, 64, 128, 128), BLUE));
        reconcile(&mut a, &mut b);

        assert_eq!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn image_syncer_merge_returns_bytes_only_when_pixels_change() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = ImageSyncer::new("pic.png");
        let mut b = ImageSyncer::new("pic.png");
        let base = solid(64, 64, [1, 2, 3, 255]);
        a.observe(&encode_rgba(base.w, base.h, &base.px));
        let d = a.push_delta().expect("dirty tile to push");
        assert!(b.merge(&d).is_some());
        assert!(b.merge(&d).is_none(), "duplicate delta is a no-op");
    }

    #[test]
    fn image_syncer_undecodable_input_is_skipped() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = ImageSyncer::new("pic.png");
        assert!(!a.observe(b"not a png"));
        assert!(a.is_undecodable());
        assert!(TileImage::parse_sv(&a.state_vector()).is_some());
    }

    #[test]
    fn image_syncer_merges_never_overwrite_an_undecodable_file() {
        use crate::file_types::strategy::SyncStrategy;
        let mut a = ImageSyncer::new("pic.png");
        let mut b = ImageSyncer::new("pic.png");
        let white = solid(64, 64, WHITE);
        let base = encode_rgba(white.w, white.h, &white.px);
        a.observe(&base);
        b.merge(&a.push_delta().unwrap());
        assert!(!b.observe(b"GIF89a"));
        assert!(b.is_undecodable());
        let red = solid(64, 64, RED);
        a.observe(&encode_rgba(red.w, red.h, &red.px));
        assert!(b.merge(&a.push_delta().unwrap()).is_none(), "the undecodable file is kept");
        assert_eq!(b.fingerprint(), a.fingerprint(), "the state still merged");
        b.observe(&base);
        assert!(!b.is_undecodable());
        let blue = solid(64, 64, BLUE);
        a.observe(&encode_rgba(blue.w, blue.h, &blue.px));
        assert!(b.merge(&a.push_delta().unwrap()).is_some(), "writes resume");
    }

    #[test]
    fn image_syncer_kind_and_fingerprint_match_core() {
        use crate::file_types::strategy::{Kind, SyncStrategy};
        let a = ImageSyncer::new("x.png");
        assert_eq!(a.kind(), Kind::Image);
        assert_eq!(a.fingerprint(), TileImage::new().fingerprint());
        assert_eq!(a.fingerprint(), *blake3::hash(b"").as_bytes());

        let b = ImageSyncer::new("x.png");
        assert_eq!(a.state_vector(), b.state_vector());
        assert_eq!(a.fingerprint(), b.fingerprint());
    }
}
