use crate::graphics::prelude::*;
use imageflow_types::{Color, RoundCornersMode};
use linear_srgb::default::{
    srgb_u8_to_linear, srgb_u8_to_linear_premultiply_rgba_slice,
    unpremultiply_linear_to_srgb_rgba_slice,
};
use zenblend::mask::{MaskSource, RoundedRectMask, SpanKind};

/// Resolve a `RoundCornersMode` into per-corner pixel radii `[top_left, top_right, bottom_right, bottom_left]`
/// (matching `zenblend::mask::RoundedRectMask::new`), or `None` for `RoundCornersMode::Circle`.
fn resolve_radii(mode: RoundCornersMode, w: u32, h: u32) -> Option<[f32; 4]> {
    let smallest = w.min(h) as f32;
    let max_r = smallest / 2.0;
    match mode {
        RoundCornersMode::Circle => None,
        RoundCornersMode::Percentage(p) => Some([smallest * p.clamp(0.0, 100.0) / 200.0; 4]),
        RoundCornersMode::Pixels(p) => Some([p.clamp(0.0, max_r); 4]),
        RoundCornersMode::PercentageCustom { top_left, top_right, bottom_right, bottom_left } => {
            Some([
                smallest * top_left.clamp(0.0, 100.0) / 200.0,
                smallest * top_right.clamp(0.0, 100.0) / 200.0,
                smallest * bottom_right.clamp(0.0, 100.0) / 200.0,
                smallest * bottom_left.clamp(0.0, 100.0) / 200.0,
            ])
        }
        RoundCornersMode::PixelsCustom { top_left, top_right, bottom_right, bottom_left } => {
            Some([
                top_left.clamp(0.0, max_r),
                top_right.clamp(0.0, max_r),
                bottom_right.clamp(0.0, max_r),
                bottom_left.clamp(0.0, max_r),
            ])
        }
    }
}

const TILE_PX: usize = 64;

/// Composite a single masked RGBA8 span onto a solid linear-premultiplied matte color
/// using stack-only 64-pixel tiles via `linear-srgb` + `zenblend`.
///
/// - `mask <= 0.0` pixels are filled with `matte` directly (no float round-trip).
/// - `mask >= 1.0` pixels stay bit-identical to the input (no matte bleed on
///   semitransparent canvases and no sRGB↔linear round-trip inside corner bounding boxes).
/// - Contiguous `0.0 < mask < 1.0` runs (the 1-px antialiased corner arc) are blended in
///   premultiplied linear f32 via `zenblend::mask_row` (transparent matte) or
///   `zenblend::lerp_row` (non-transparent matte: `fg * m + matte * (1 - m)`).
fn composite_partial_span(
    pixels: &mut [rgb::RGBA8],
    mask_slice: &[f32],
    matte: rgb::RGBA8,
    matte_tile: &[f32; TILE_PX * 4],
) {
    let mut fg_tile = [0.0f32; TILE_PX * 4];
    let mut out_tile = [0.0f32; TILE_PX * 4];
    let len = pixels.len();
    let mut i = 0;
    while i < len {
        let m = mask_slice[i];
        if m <= 0.0 {
            pixels[i] = matte;
            i += 1;
            continue;
        }
        if m >= 1.0 {
            i += 1;
            continue;
        }
        let lo = i;
        i += 1;
        while i < len && mask_slice[i] > 0.0 && mask_slice[i] < 1.0 {
            i += 1;
        }
        for (px_chunk, m_chunk) in
            pixels[lo..i].chunks_mut(TILE_PX).zip(mask_slice[lo..i].chunks(TILE_PX))
        {
            let n_px = px_chunk.len();
            let n_f = n_px * 4;
            let fg = &mut fg_tile[..n_f];
            let tile_bytes: &mut [u8] = bytemuck::cast_slice_mut(px_chunk);

            srgb_u8_to_linear_premultiply_rgba_slice(tile_bytes, fg);
            let blended: &mut [f32] = if matte.a == 0 {
                zenblend::mask_row(fg, m_chunk);
                fg
            } else {
                let out = &mut out_tile[..n_f];
                zenblend::lerp_row(&matte_tile[..n_f], fg, m_chunk, out);
                out
            };
            unpremultiply_linear_to_srgb_rgba_slice(blended);

            for (f_px, out_px) in blended.as_chunks::<4>().0.iter().zip(px_chunk.iter_mut()) {
                let a = (f_px[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                if a == 0 {
                    *out_px = rgb::RGBA8::new(0, 0, 0, 0);
                } else {
                    out_px.r = (f_px[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    out_px.g = (f_px[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    out_px.b = (f_px[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    out_px.a = a;
                }
            }
        }
    }
}

pub fn flow_bitmap_rgba_clear_around_rounded_corners(
    b: &mut Bitmap,
    round_corners_mode: RoundCornersMode,
    color: Color,
) -> Result<(), FlowError> {
    if b.pixel_layout() != PixelLayout::RGBA {
        return Err(nerror!(ErrorKind::InvalidArgument, "Only RGBA supported for rounded corners"));
    }

    let w = b.w();
    let h = b.h();
    if w == 0 || h == 0 {
        return Ok(());
    }

    let matte32 = color.to_color_32().map_err(|e| FlowError::from(e).at(here!()))?;
    let matte = matte32.to_rgba8();
    let matte_a_f32 = f32::from(matte.a) / 255.0;
    let matte_premul = [
        srgb_u8_to_linear(matte.r) * matte_a_f32,
        srgb_u8_to_linear(matte.g) * matte_a_f32,
        srgb_u8_to_linear(matte.b) * matte_a_f32,
        matte_a_f32,
    ];
    let mut matte_tile = [0.0f32; TILE_PX * 4];
    for px in matte_tile.as_chunks_mut::<4>().0 {
        *px = matte_premul;
    }

    // `Circle` centers a `min(w, h) × min(w, h)` circle inside non-square canvases
    // and fills the outer top/bottom/left/right bars with `matte`.
    let (offset_x, offset_y, active_w, active_h, mask) =
        match resolve_radii(round_corners_mode, w, h) {
            Some(radii) => (0u32, 0u32, w, h, RoundedRectMask::new(w, h, radii)),
            None => {
                let side = w.min(h);
                let ox = (w - side) / 2;
                let oy = (h - side) / 2;
                (ox, oy, side, side, RoundedRectMask::circle(side, side))
            }
        };

    if offset_y > 0 {
        b.fill_rectangle(matte32, 0, 0, w, offset_y).map_err(|e| e.at(here!()))?;
    }
    if offset_y + active_h < h {
        b.fill_rectangle(matte32, 0, offset_y + active_h, w, h).map_err(|e| e.at(here!()))?;
    }

    let mut mask_row_buf = Vec::new();
    mask_row_buf.try_reserve_exact(active_w as usize).map_err(|_| err_oom!())?;
    mask_row_buf.resize(active_w as usize, 1.0f32);

    let ox = offset_x as usize;
    let active_end_x = ox + active_w as usize;

    for mask_y in 0..active_h {
        let y = offset_y + mask_y;
        let row_pixels = bytemuck::cast_slice_mut::<u8, rgb::RGBA8>(b.row_mut(y).unwrap());

        if ox > 0 {
            row_pixels[..ox].fill(matte);
        }
        if active_end_x < w as usize {
            row_pixels[active_end_x..w as usize].fill(matte);
        }

        let active_pixels = &mut row_pixels[ox..active_end_x];
        let spans = mask.mask_spans(&mut mask_row_buf, mask_y);
        for span in spans.iter() {
            let start = span.start as usize;
            let end = span.end as usize;
            match span.kind {
                SpanKind::Opaque => {}
                SpanKind::Transparent => {
                    active_pixels[start..end].fill(matte);
                }
                SpanKind::Partial => {
                    composite_partial_span(
                        &mut active_pixels[start..end],
                        &mask_row_buf[start..end],
                        matte,
                        &matte_tile,
                    );
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::bitmaps::BitmapCompositing;

    fn make_solid_bitmap(w: u32, h: u32, px: [u8; 4]) -> Bitmap {
        let mut bm =
            Bitmap::create_u8(w, h, PixelLayout::RGBA, true, BitmapCompositing::BlendWithSelf)
                .unwrap();
        for row in bm.rows_mut() {
            for chunk in row.as_chunks_mut::<4>().0 {
                *chunk = px;
            }
        }
        bm
    }

    fn pixel_at(b: &Bitmap, x: u32, y: u32) -> [u8; 4] {
        let row = b.row(y).unwrap();
        let i = x as usize * 4;
        [row[i], row[i + 1], row[i + 2], row[i + 3]]
    }

    #[test]
    fn custom_radii_respect_corner_order() {
        let mut bm = make_solid_bitmap(60, 60, [255, 255, 0, 255]);
        let blue = Color::Srgb(imageflow_types::ColorSrgb::Hex("0000FFFF".to_owned()));
        flow_bitmap_rgba_clear_around_rounded_corners(
            &mut bm,
            RoundCornersMode::PixelsCustom {
                top_left: 0.0,
                top_right: 10.0,
                bottom_right: 20.0,
                bottom_left: 25.0,
            },
            blue,
        )
        .unwrap();

        // Top-left (radius 0) stays yellow.
        assert_eq!(pixel_at(&bm, 0, 0), [255, 255, 0, 255]);
        // Top-right (radius 10): corner is blue, (45, 5) is yellow.
        assert_eq!(pixel_at(&bm, 59, 0), [0, 0, 255, 255]);
        // Bottom-right (radius 20): corner is blue, (55, 55) is blue (outside r=20 arc).
        assert_eq!(pixel_at(&bm, 59, 59), [0, 0, 255, 255]);
        // Bottom-left (radius 25 > 20): corner (0, 59) and (5, 55) are blue, while (54, 54) near BR
        // vs (5, 54) near BL confirms bottom_left has the larger cutout than bottom_right.
        assert_eq!(pixel_at(&bm, 0, 59), [0, 0, 255, 255]);
        assert_eq!(pixel_at(&bm, 5, 54), [0, 0, 255, 255]);
        // Center stays untouched yellow.
        assert_eq!(pixel_at(&bm, 30, 30), [255, 255, 0, 255]);
    }

    #[test]
    fn transparent_on_transparent_produces_zero_without_nan() {
        let mut bm = make_solid_bitmap(20, 20, [0, 0, 0, 0]);
        flow_bitmap_rgba_clear_around_rounded_corners(
            &mut bm,
            RoundCornersMode::Pixels(10.0),
            Color::Transparent,
        )
        .unwrap();
        for y in 0..20 {
            for x in 0..20 {
                assert_eq!(pixel_at(&bm, x, y), [0, 0, 0, 0]);
            }
        }
    }

    #[test]
    fn circle_centers_on_wide_and_tall_canvases() {
        let black = Color::Srgb(imageflow_types::ColorSrgb::Hex("000000FF".to_owned()));
        let mut wide = make_solid_bitmap(40, 20, [255, 255, 255, 255]);
        flow_bitmap_rgba_clear_around_rounded_corners(
            &mut wide,
            RoundCornersMode::Circle,
            black.clone(),
        )
        .unwrap();
        // Left & right 10px bars cleared to black; center stays white.
        assert_eq!(pixel_at(&wide, 0, 10), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&wide, 9, 10), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&wide, 39, 10), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&wide, 20, 10), [255, 255, 255, 255]);

        let mut tall = make_solid_bitmap(20, 40, [255, 255, 255, 255]);
        flow_bitmap_rgba_clear_around_rounded_corners(&mut tall, RoundCornersMode::Circle, black)
            .unwrap();
        // Top & bottom 10px bars cleared to black; center stays white.
        assert_eq!(pixel_at(&tall, 10, 0), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&tall, 10, 9), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&tall, 10, 39), [0, 0, 0, 255]);
        assert_eq!(pixel_at(&tall, 10, 20), [255, 255, 255, 255]);
    }

    #[test]
    fn semitransparent_canvas_inside_corner_bbox_stays_untouched() {
        let fg = [0xdd, 0xee, 0xcc, 0x88];
        let mut bm = make_solid_bitmap(100, 99, fg);
        let matte = Color::Srgb(imageflow_types::ColorSrgb::Hex("000000BB".to_owned()));
        flow_bitmap_rgba_clear_around_rounded_corners(
            &mut bm,
            RoundCornersMode::PixelsCustom {
                top_left: 0.0,
                top_right: 1.0,
                bottom_right: 50.0,
                bottom_left: 20.0,
            },
            matte,
        )
        .unwrap();

        // Interior pixels inside the bottom-right (r=49.5) and bottom-left (r=20)
        // corner bounding boxes stay bit-identical to the semitransparent canvas.
        assert_eq!(pixel_at(&bm, 60, 60), fg);
        assert_eq!(pixel_at(&bm, 15, 85), fg);
        // Exterior corner pixels equal the matte color.
        assert_eq!(pixel_at(&bm, 99, 98), [0, 0, 0, 0xbb]);
        assert_eq!(pixel_at(&bm, 0, 98), [0, 0, 0, 0xbb]);
    }
}
