//! PNG codec + tile CRDT for image merge (DESIGN.md §17.4).

use std::io::Cursor;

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
}
