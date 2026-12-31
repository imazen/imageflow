use crate::graphics::prelude::*;
use rgb::RGBA8;

#[inline]
fn blend_matte_pixel(
    pixel: &mut RGBA8,
    matte: RGBA8,
    matte_a: f32,
    matte_r: f32,
    matte_g: f32,
    matte_b: f32,
    colorcontext: &ColorContext,
) {
    let alpha_to_float = 1.0f32 / 255.0f32;
    let pixel_a = pixel.a;
    if pixel_a == 0 {
        *pixel = matte;
    } else if pixel_a != 255 {
        let pixel_a_f32 = pixel_a as i32 as f32 * alpha_to_float;
        let ma = (1.0f32 - pixel_a_f32) * matte_a;
        let final_a: f32 = ma + pixel_a_f32;
        if final_a <= 0.0 {
            *pixel = RGBA8 { r: 0, g: 0, b: 0, a: 0 };
            return;
        }
        *pixel = RGBA8 {
            r: colorcontext.floatspace_to_srgb(
                (colorcontext.srgb_to_floatspace(pixel.r) * pixel_a_f32 + matte_r * ma) / final_a,
            ),
            g: colorcontext.floatspace_to_srgb(
                (colorcontext.srgb_to_floatspace(pixel.g) * pixel_a_f32 + matte_g * ma) / final_a,
            ),
            b: colorcontext.floatspace_to_srgb(
                (colorcontext.srgb_to_floatspace(pixel.b) * pixel_a_f32 + matte_b * ma) / final_a,
            ),
            a: uchar_clamp_ff(255f32 * final_a),
        };
    }
}

/// Apply a matte color to a packed RGBA8 byte slice in place (length must be a
/// multiple of 4). Used by encoders on private pixel copies so shared bitmaps
/// are never mutated.
pub fn apply_matte_rgba_bytes(
    bytes: &mut [u8],
    matte_color: imageflow_types::Color,
) -> Result<(), FlowError> {
    let colorcontext = ColorContext::new(WorkingFloatspace::LinearRGB, 0f32);
    let matte = matte_color.to_color_32().map_err(|e| FlowError::from(e).at(here!()))?.to_rgba8();
    let alpha_to_float = 1.0f32 / 255.0f32;
    let matte_a = matte.a as f32 * alpha_to_float;
    let matte_r = colorcontext.srgb_to_floatspace(matte.r);
    let matte_g = colorcontext.srgb_to_floatspace(matte.g);
    let matte_b = colorcontext.srgb_to_floatspace(matte.b);

    for px in bytes.as_chunks_mut::<4>().0 {
        let mut rgba = RGBA8 { r: px[0], g: px[1], b: px[2], a: px[3] };
        blend_matte_pixel(&mut rgba, matte, matte_a, matte_r, matte_g, matte_b, &colorcontext);
        px[0] = rgba.r;
        px[1] = rgba.g;
        px[2] = rgba.b;
        px[3] = rgba.a;
    }
    Ok(())
}

/// Apply a matte color in linear RGB while streaming strided 4bpp RGBA8 rows
/// directly into a packed 3bpp RGB8 buffer (`dst_rgb.len() == w * h * 3`).
/// Matches `apply_matte` / `apply_matte_rgba_bytes` 0-LSB exact without an
/// intermediate 4bpp copy.
pub fn apply_matte_rgba_to_rgb_strided(
    src: &[u8],
    dst_rgb: &mut [u8],
    w: usize,
    h: usize,
    src_stride: usize,
    matte_color: imageflow_types::Color,
) -> Result<(), FlowError> {
    let colorcontext = ColorContext::new(WorkingFloatspace::LinearRGB, 0f32);
    let matte = matte_color.to_color_32().map_err(|e| FlowError::from(e).at(here!()))?.to_rgba8();
    let alpha_to_float = 1.0f32 / 255.0f32;
    let matte_a = matte.a as f32 * alpha_to_float;
    let matte_r = colorcontext.srgb_to_floatspace(matte.r);
    let matte_g = colorcontext.srgb_to_floatspace(matte.g);
    let matte_b = colorcontext.srgb_to_floatspace(matte.b);

    let row_bytes = w * 4;
    let mut dst_pos = 0usize;
    for y in 0..h {
        let row = &src[y * src_stride..y * src_stride + row_bytes];
        for px in row.as_chunks::<4>().0 {
            let mut rgba = RGBA8 { r: px[0], g: px[1], b: px[2], a: px[3] };
            blend_matte_pixel(&mut rgba, matte, matte_a, matte_r, matte_g, matte_b, &colorcontext);
            dst_rgb[dst_pos] = rgba.r;
            dst_rgb[dst_pos + 1] = rgba.g;
            dst_rgb[dst_pos + 2] = rgba.b;
            dst_pos += 3;
        }
    }
    Ok(())
}

//noinspection RsBorrowChecker,RsBorrowChecker
pub fn apply_matte(
    b: &mut BitmapWindowMut<RGBA8>,
    matte_color: imageflow_types::Color,
) -> Result<(), FlowError> {
    // There's nothing to do unless alpha is meaningful
    if !b.info().alpha_meaningful() {
        return Ok(());
    }

    let colorcontext = ColorContext::new(WorkingFloatspace::LinearRGB, 0f32);

    let matte = matte_color.to_color_32().map_err(|e| FlowError::from(e).at(here!()))?.to_rgba8();

    let alpha_to_float = (1.0f32) / 255.0f32;

    let matte_a = matte.a as f32 * alpha_to_float;
    let matte_r = colorcontext.srgb_to_floatspace(matte.r);
    let matte_g = colorcontext.srgb_to_floatspace(matte.g);
    let matte_b = colorcontext.srgb_to_floatspace(matte.b);

    for mut row in b.scanlines() {
        for pixel in row.row_mut() {
            blend_matte_pixel(pixel, matte, matte_a, matte_r, matte_g, matte_b, &colorcontext);
        }
    }

    Ok(())
}
