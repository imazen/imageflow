use crate::graphics::prelude::*;
use itertools::Itertools;
use rgb::{alt::BGRA8, Bgra};

#[inline]
fn blend_matte_pixel(
    pixel: &mut BGRA8,
    matte: BGRA8,
    matte_a: f32,
    matte_b: f32,
    matte_g: f32,
    matte_r: f32,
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
            *pixel = Bgra::<u8> { b: 0, g: 0, r: 0, a: 0 };
            return;
        }
        *pixel = Bgra::<u8> {
            b: colorcontext.floatspace_to_srgb(
                (colorcontext.srgb_to_floatspace(pixel.b) * pixel_a_f32 + matte_b * ma) / final_a,
            ),
            g: colorcontext.floatspace_to_srgb(
                (colorcontext.srgb_to_floatspace(pixel.g) * pixel_a_f32 + matte_g * ma) / final_a,
            ),
            r: colorcontext.floatspace_to_srgb(
                (colorcontext.srgb_to_floatspace(pixel.r) * pixel_a_f32 + matte_r * ma) / final_a,
            ),
            a: uchar_clamp_ff(255f32 * final_a),
        };
    }
}

/// Apply a matte color to a packed BGRA8 byte slice in place (length must be a
/// multiple of 4). Used by encoders on private pixel copies so shared bitmaps
/// are never mutated.
pub fn apply_matte_bgra_bytes(
    bytes: &mut [u8],
    matte_color: imageflow_types::Color,
) -> Result<(), FlowError> {
    let colorcontext = ColorContext::new(WorkingFloatspace::LinearRGB, 0f32);
    let matte = matte_color.to_color_32().map_err(|e| FlowError::from(e).at(here!()))?.to_bgra8();
    let alpha_to_float = 1.0f32 / 255.0f32;
    let matte_a = matte.a as f32 * alpha_to_float;
    let matte_b = colorcontext.srgb_to_floatspace(matte.b);
    let matte_g = colorcontext.srgb_to_floatspace(matte.g);
    let matte_r = colorcontext.srgb_to_floatspace(matte.r);

    for px in bytes.as_chunks_mut::<4>().0 {
        let mut bgra = Bgra::<u8> { b: px[0], g: px[1], r: px[2], a: px[3] };
        blend_matte_pixel(&mut bgra, matte, matte_a, matte_b, matte_g, matte_r, &colorcontext);
        px[0] = bgra.b;
        px[1] = bgra.g;
        px[2] = bgra.r;
        px[3] = bgra.a;
    }
    Ok(())
}

//noinspection RsBorrowChecker,RsBorrowChecker
pub fn apply_matte(
    b: &mut BitmapWindowMut<BGRA8>,
    matte_color: imageflow_types::Color,
) -> Result<(), FlowError> {
    // There's nothing to do unless it's BGRA
    if !b.info().alpha_meaningful() {
        return Ok(());
    }

    let colorcontext = ColorContext::new(WorkingFloatspace::LinearRGB, 0f32);

    let matte = matte_color.to_color_32().map_err(|e| FlowError::from(e).at(here!()))?.to_bgra8();

    let alpha_to_float = (1.0f32) / 255.0f32;

    let matte_a = matte.a as f32 * alpha_to_float;
    let matte_b = colorcontext.srgb_to_floatspace(matte.b);
    let matte_g = colorcontext.srgb_to_floatspace(matte.g);
    let matte_r = colorcontext.srgb_to_floatspace(matte.r);

    for mut row in b.scanlines() {
        for pixel in row.row_mut() {
            blend_matte_pixel(pixel, matte, matte_a, matte_b, matte_g, matte_r, &colorcontext);
        }
    }

    Ok(())
}
