use crate::graphics::bitmaps::BitmapCompositing;
use crate::graphics::prelude::*;
use imageflow_types::ScalingFloatspace;
use zenpixels::{Orientation, PixelRect, PixelView, PixelViewMut};
use zenresize::{
    AlphaMode, ChannelOrder, ColorSpace, Filter as ZenFilter, PixelFormat, ResizeConfig,
    SampleLayout, SampleType, SolidBackground, StreamingResize,
};

#[derive(Copy, Clone)]
pub struct ScaleAndRenderParams {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub sharpen_percent_goal: f32,
    pub interpolation_filter: imageflow_types::Filter,
    pub scale_in_colorspace: ScalingFloatspace,
    pub orientation: Orientation,
}

pub fn scale_and_render(
    input: &Bitmap,
    canvas: &mut Bitmap,
    compositing: BitmapCompositing,
    info: &ScaleAndRenderParams,
) -> Result<(), FlowError> {
    let end_y = info.y.checked_add(info.h).ok_or_else(|| {
        nerror!(ErrorKind::InvalidArgument, "Destination rectangle y+h overflows u32")
    })?;
    let end_x = info.x.checked_add(info.w).ok_or_else(|| {
        nerror!(ErrorKind::InvalidArgument, "Destination rectangle x+w overflows u32")
    })?;
    if end_y > canvas.h() || end_x > canvas.w() {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "Destination rectangle for scale2d is out of bounds"
        ));
    }
    if input.pixel_layout() != PixelLayout::RGBA {
        return Err(nerror!(ErrorKind::MethodNotImplemented));
    }
    if canvas.pixel_layout() != PixelLayout::RGBA {
        return Err(nerror!(ErrorKind::MethodNotImplemented));
    }

    let alpha_meaningful = input.alpha_meaningful();
    let canvas_alpha_meaningful = canvas.alpha_meaningful();
    let linear = info.scale_in_colorspace == ScalingFloatspace::Linear;
    let zen_filter = map_filter(info.interpolation_filter);

    let input_view = input.as_pixel_view();
    let mut canvas_view = canvas.as_pixel_view_mut();
    let mut cropped_canvas =
        canvas_view
            .crop_mut(PixelRect::new(info.x, info.y, info.w, info.h))
            .map_err(|_| nerror!(ErrorKind::InvalidArgument, "Crop window out of bounds"))?;

    match compositing {
        BitmapCompositing::ReplaceSelf => {
            resize_to_canvas(
                &input_view,
                &mut cropped_canvas,
                info,
                zen_filter,
                linear,
                alpha_meaningful,
            )?;
        }
        BitmapCompositing::BlendWithMatte(ref color) => {
            if !alpha_meaningful {
                // Opaque source ignores the matte completely; direct resize also honors sRGB mode.
                resize_to_canvas(
                    &input_view,
                    &mut cropped_canvas,
                    info,
                    zen_filter,
                    linear,
                    alpha_meaningful,
                )?;
            } else if !linear {
                // zenresize::StreamingResize::with_background forces linear=true; fall back to
                // resize_and_composite (canvas is already filled with `color`) to honor sRGB mode.
                resize_and_composite(
                    &input_view,
                    &mut cropped_canvas,
                    info,
                    zen_filter,
                    linear,
                    alpha_meaningful,
                    canvas_alpha_meaningful,
                )?;
            } else {
                let rgba = color.to_rgba8().unwrap_or(rgb::RGBA8::new(0, 0, 0, 0));
                resize_with_matte(
                    &input_view,
                    &mut cropped_canvas,
                    info,
                    zen_filter,
                    linear,
                    alpha_meaningful,
                    rgba,
                )?;
            }
        }
        BitmapCompositing::BlendWithSelf => {
            resize_and_composite(
                &input_view,
                &mut cropped_canvas,
                info,
                zen_filter,
                linear,
                alpha_meaningful,
                canvas_alpha_meaningful,
            )?;
        }
    }
    drop(cropped_canvas);
    drop(canvas_view);
    canvas.set_compositing(BitmapCompositing::BlendWithSelf);
    Ok(())
}

/// Pre-orientation resize dimensions that yield `(info.w, info.h)` after `info.orientation`.
#[inline]
fn pre_orient_dims(info: &ScaleAndRenderParams) -> (u32, u32) {
    if info.orientation.swaps_axes() {
        (info.h, info.w)
    } else {
        (info.w, info.h)
    }
}

/// Direct u8→u8 resize, writing output rows straight to the canvas.
fn resize_to_canvas(
    input: &PixelView<'_>,
    canvas: &mut PixelViewMut<'_>,
    info: &ScaleAndRenderParams,
    filter: ZenFilter,
    linear: bool,
    alpha_meaningful: bool,
) -> Result<(), FlowError> {
    let desc = pixel_desc(alpha_meaningful);
    let (resize_w, resize_h) = pre_orient_dims(info);
    let mut builder = ResizeConfig::builder(input.width(), input.height(), resize_w, resize_h)
        .filter(filter)
        .format(desc);
    if info.sharpen_percent_goal > 0.0 {
        builder = builder.resize_sharpen(info.sharpen_percent_goal);
    }
    if linear {
        builder = builder.linear();
    } else {
        builder = builder.srgb();
    }
    let config = builder.build();
    let mut stream = StreamingResize::new(&config);
    if !info.orientation.is_identity() {
        stream = stream.with_orientation(info.orientation);
    }

    drain_resize_u8(input, &mut stream, canvas, alpha_meaningful)
}

/// Resize with a solid matte color background (u8→u8).
fn resize_with_matte(
    input: &PixelView<'_>,
    canvas: &mut PixelViewMut<'_>,
    info: &ScaleAndRenderParams,
    filter: ZenFilter,
    linear: bool,
    alpha_meaningful: bool,
    matte: rgb::RGBA8,
) -> Result<(), FlowError> {
    let desc = pixel_desc(alpha_meaningful);
    let (resize_w, resize_h) = pre_orient_dims(info);
    let mut builder = ResizeConfig::builder(input.width(), input.height(), resize_w, resize_h)
        .filter(filter)
        .format(desc.clone());
    if info.sharpen_percent_goal > 0.0 {
        builder = builder.resize_sharpen(info.sharpen_percent_goal);
    }
    if linear {
        builder = builder.linear();
    } else {
        builder = builder.srgb();
    }
    let config = builder.build();

    let bg = SolidBackground::from_srgb_u8(matte.r, matte.g, matte.b, matte.a, &desc);
    let mut stream = StreamingResize::with_background(&config, bg).map_err(|e| {
        FlowError::from_at_error(ErrorKind::InvalidState, "zenresize composite", &e)
    })?;
    if !info.orientation.is_identity() {
        stream = stream.with_orientation(info.orientation);
    }

    drain_resize_u8(input, &mut stream, canvas, alpha_meaningful)
}

/// Resize to linear f32, then composite over existing canvas.
fn resize_and_composite(
    input: &PixelView<'_>,
    canvas: &mut PixelViewMut<'_>,
    info: &ScaleAndRenderParams,
    filter: ZenFilter,
    linear: bool,
    alpha_meaningful: bool,
    canvas_alpha_meaningful: bool,
) -> Result<(), FlowError> {
    let in_desc = pixel_desc(alpha_meaningful);
    // Output linear f32 so we can composite in linear space. `next_output_row_f32` undoes the
    // resizer's internal premultiplication, so rows with meaningful alpha arrive straight.
    let out_desc = if alpha_meaningful {
        PixelFormat::RGBAF32_LINEAR
    } else {
        // No meaningful alpha → treat as 4-channel with undefined padding lane
        PixelFormat::new(
            SampleLayout::new(SampleType::F32, ChannelOrder::Rgbx),
            ColorSpace::LINEAR_SRGB.with_alpha(AlphaMode::Undefined),
        )
        .expect("RGBX F32 linear format is valid")
    };

    let (resize_w, resize_h) = pre_orient_dims(info);
    let mut builder = ResizeConfig::builder(input.width(), input.height(), resize_w, resize_h)
        .filter(filter)
        .input(in_desc)
        .output(out_desc);
    if info.sharpen_percent_goal > 0.0 {
        builder = builder.resize_sharpen(info.sharpen_percent_goal);
    }
    if linear {
        builder = builder.linear();
    } else {
        builder = builder.srgb();
    }
    let config = builder.build();
    let mut stream = StreamingResize::new(&config);
    if !info.orientation.is_identity() {
        stream = stream.with_orientation(info.orientation);
    }

    let mut out_y = 0u32;

    for y in 0..input.height() {
        stream.push_row(input.row(y)).map_err(|e| {
            FlowError::from_at_error(ErrorKind::InvalidState, "zenresize push_row", &e)
        })?;
        while let Some(f32_row) = stream.next_output_row_f32() {
            let canvas_row = canvas.row_mut(out_y);
            composite_f32_over_srgb_u8(
                linear,
                f32_row,
                canvas_row,
                alpha_meaningful,
                canvas_alpha_meaningful,
            );
            out_y += 1;
        }
    }
    let remaining = stream.finish();
    for _ in 0..remaining {
        let f32_row = stream
            .next_output_row_f32()
            .ok_or_else(|| nerror!(ErrorKind::InvalidState, "finish promised rows but got none"))?;
        let canvas_row = canvas.row_mut(out_y);
        composite_f32_over_srgb_u8(
            linear,
            f32_row,
            canvas_row,
            alpha_meaningful,
            canvas_alpha_meaningful,
        );
        out_y += 1;
    }
    Ok(())
}

/// Push all input rows and drain u8 output rows to the canvas.
fn drain_resize_u8<B: zenresize::Background>(
    input: &PixelView<'_>,
    stream: &mut StreamingResize<B>,
    canvas: &mut PixelViewMut<'_>,
    alpha_meaningful: bool,
) -> Result<(), FlowError> {
    let out_row_len = canvas.width() as usize * 4;
    let mut out_y = 0u32;

    for y in 0..input.height() {
        stream.push_row(input.row(y)).map_err(|e| {
            FlowError::from_at_error(ErrorKind::InvalidState, "zenresize push_row", &e)
        })?;
        while let Some(row) = stream.next_output_row() {
            let dest = canvas.row_mut(out_y);
            dest[..out_row_len].copy_from_slice(&row[..out_row_len]);
            if !alpha_meaningful {
                // Ensure alpha=255 when alpha isn't meaningful
                for pixel in dest[..out_row_len].as_chunks_mut::<4>().0 {
                    pixel[3] = 255;
                }
            }
            out_y += 1;
        }
    }
    let remaining = stream.finish();
    for _ in 0..remaining {
        let row = stream
            .next_output_row()
            .ok_or_else(|| nerror!(ErrorKind::InvalidState, "finish promised rows but got none"))?;
        let dest = canvas.row_mut(out_y);
        dest[..out_row_len].copy_from_slice(&row[..out_row_len]);
        if !alpha_meaningful {
            for pixel in dest[..out_row_len].as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        out_y += 1;
    }
    Ok(())
}

/// Composite a float row (RGBA order, straight alpha, linear or sRGB) over an sRGB u8 canvas row
/// using `linear-srgb` + `zenblend` on stack-only 64-pixel tiles.
///
/// When the source has no meaningful alpha its pixels replace the canvas. When the canvas has
/// none it is opaque, whatever value its unused alpha byte holds.
fn composite_f32_over_srgb_u8(
    linear: bool,
    src: &[f32],
    canvas: &mut [u8],
    src_alpha_meaningful: bool,
    canvas_alpha_meaningful: bool,
) {
    const TILE_PX: usize = 64;
    let len = src.len().min(canvas.len()) & !3;
    let src = &src[..len];
    let canvas = &mut canvas[..len];

    if !src_alpha_meaningful {
        if linear {
            let mut tile = [0.0f32; TILE_PX * 4];
            for (s_chunk, c_chunk) in src.chunks(TILE_PX * 4).zip(canvas.chunks_mut(TILE_PX * 4)) {
                let n = s_chunk.len();
                let buf = &mut tile[..n];
                buf.copy_from_slice(s_chunk);
                linear_srgb::default::linear_to_srgb_rgba_slice(buf);
                for (f_px, c_px) in
                    buf.as_chunks::<4>().0.iter().zip(c_chunk.as_chunks_mut::<4>().0)
                {
                    c_px[0] = (f_px[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    c_px[1] = (f_px[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    c_px[2] = (f_px[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                    c_px[3] = 255;
                }
            }
        } else {
            for (s_px, c_px) in src.as_chunks::<4>().0.iter().zip(canvas.as_chunks_mut::<4>().0) {
                c_px[0] = (s_px[0].clamp(0.0, 1.0) * 255.0).round() as u8;
                c_px[1] = (s_px[1].clamp(0.0, 1.0) * 255.0).round() as u8;
                c_px[2] = (s_px[2].clamp(0.0, 1.0) * 255.0).round() as u8;
                c_px[3] = 255;
            }
        }
        return;
    }

    const UNPREMUL_THRESH: f32 = 1.0 / 1024.0;
    let mut fg_tile = [0.0f32; TILE_PX * 4];
    let mut bg_tile = [0.0f32; TILE_PX * 4];
    for (s_chunk, c_chunk) in src.chunks(TILE_PX * 4).zip(canvas.chunks_mut(TILE_PX * 4)) {
        let n = s_chunk.len();
        let fg = &mut fg_tile[..n];
        let bg = &mut bg_tile[..n];

        for (s_px, f_px) in s_chunk.as_chunks::<4>().0.iter().zip(fg.as_chunks_mut::<4>().0) {
            let raw_a = s_px[3];
            if raw_a > UNPREMUL_THRESH {
                f_px[0] = s_px[0] * raw_a;
                f_px[1] = s_px[1] * raw_a;
                f_px[2] = s_px[2] * raw_a;
                f_px[3] = raw_a.min(1.0);
            } else if raw_a > 0.0 {
                // zenresize skips unpremultiplication at or below 1/1024, so s_px[0..3]
                // is already premultiplied; clamp negative ringing on sub-LSB alpha.
                f_px[0] = s_px[0].max(0.0);
                f_px[1] = s_px[1].max(0.0);
                f_px[2] = s_px[2].max(0.0);
                f_px[3] = raw_a;
            } else {
                *f_px = [0.0; 4];
            }
        }

        if linear {
            if canvas_alpha_meaningful {
                linear_srgb::default::srgb_u8_to_linear_premultiply_rgba_slice(c_chunk, bg);
            } else {
                linear_srgb::default::srgb_u8_to_linear_rgba_slice(c_chunk, bg);
                for b_px in bg.as_chunks_mut::<4>().0 {
                    b_px[3] = 1.0;
                }
            }
            zenblend::blend_row(fg, bg, zenblend::BlendMode::SrcOver);
            linear_srgb::default::unpremultiply_linear_to_srgb_rgba_slice(fg);
            for (f_px, c_px) in fg.as_chunks::<4>().0.iter().zip(c_chunk.as_chunks_mut::<4>().0) {
                c_px[0] = (f_px[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                c_px[1] = (f_px[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                c_px[2] = (f_px[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                c_px[3] = (f_px[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            }
        } else {
            const INV_255: f32 = 1.0 / 255.0;
            for (c_px, b_px) in c_chunk.as_chunks::<4>().0.iter().zip(bg.as_chunks_mut::<4>().0) {
                let a = if canvas_alpha_meaningful { f32::from(c_px[3]) * INV_255 } else { 1.0 };
                b_px[0] = f32::from(c_px[0]) * INV_255 * a;
                b_px[1] = f32::from(c_px[1]) * INV_255 * a;
                b_px[2] = f32::from(c_px[2]) * INV_255 * a;
                b_px[3] = a;
            }
            zenblend::blend_row(fg, bg, zenblend::BlendMode::SrcOver);
            for (f_px, c_px) in fg.as_chunks::<4>().0.iter().zip(c_chunk.as_chunks_mut::<4>().0) {
                let a = f_px[3].clamp(0.0, 1.0);
                if a <= UNPREMUL_THRESH {
                    *c_px = [0, 0, 0, 0];
                } else {
                    let inv_a = 1.0 / a;
                    c_px[0] = ((f_px[0] * inv_a).clamp(0.0, 1.0) * 255.0).round() as u8;
                    c_px[1] = ((f_px[1] * inv_a).clamp(0.0, 1.0) * 255.0).round() as u8;
                    c_px[2] = ((f_px[2] * inv_a).clamp(0.0, 1.0) * 255.0).round() as u8;
                    c_px[3] = (a * 255.0).round() as u8;
                }
            }
        }
    }
}

/// Build the PixelFormat for RGBA u8 sRGB with the right alpha mode.
fn pixel_desc(alpha_meaningful: bool) -> PixelFormat {
    if alpha_meaningful {
        // Straight alpha — zenresize will premultiply internally before filtering
        PixelFormat::RGBA8_SRGB
    } else {
        // 4 channels, no meaningful alpha — treat 4th byte as padding so zenresize skips premultiply
        PixelFormat::RGBX8_SRGB
    }
}

/// Map imageflow's Filter enum to zenresize's Filter enum.
/// Both share the same filter set (zenresize was extracted from imageflow).
fn map_filter(f: imageflow_types::Filter) -> ZenFilter {
    use imageflow_types::Filter;
    match f {
        Filter::RobidouxFast => ZenFilter::RobidouxFast,
        Filter::Robidoux => ZenFilter::Robidoux,
        Filter::RobidouxSharp => ZenFilter::RobidouxSharp,
        Filter::Ginseng => ZenFilter::Ginseng,
        Filter::GinsengSharp => ZenFilter::GinsengSharp,
        Filter::Lanczos => ZenFilter::Lanczos,
        Filter::LanczosSharp => ZenFilter::LanczosSharp,
        Filter::Lanczos2 => ZenFilter::Lanczos2,
        Filter::Lanczos2Sharp => ZenFilter::Lanczos2Sharp,
        Filter::Cubic => ZenFilter::Cubic,
        Filter::CubicSharp => ZenFilter::CubicSharp,
        Filter::CatmullRom => ZenFilter::CatmullRom,
        Filter::Mitchell => ZenFilter::Mitchell,
        Filter::CubicBSpline => ZenFilter::CubicBSpline,
        Filter::Hermite => ZenFilter::Hermite,
        Filter::Jinc => ZenFilter::Jinc,
        Filter::Triangle => ZenFilter::Triangle,
        Filter::Linear => ZenFilter::Linear,
        Filter::Box => ZenFilter::Box,
        Filter::Fastest => ZenFilter::Fastest,
        Filter::NCubic => ZenFilter::NCubic,
        Filter::NCubicSharp => ZenFilter::NCubicSharp,
        // SuperRes is intercepted in `scale_render.rs` before calling `map_filter`.
        Filter::SuperRes => ZenFilter::Ginseng,
    }
}

#[cfg(test)]
mod composite_tests {
    use super::*;
    use crate::graphics::bitmaps::BitmapsContainer;

    const SIZE: u32 = 4;
    /// 50% opaque mid gray. A source channel of 0 or 255 would hide premultiplication errors.
    const HALF_GRAY: [u8; 4] = [128, 128, 128, 128];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    /// Draw a solid `source` over a solid `canvas` at the same size, returning a canvas pixel.
    fn composite(
        (source, source_alpha_meaningful): ([u8; 4], bool),
        (canvas, canvas_alpha_meaningful): ([u8; 4], bool),
    ) -> [u8; 4] {
        let mut bitmaps = BitmapsContainer::with_capacity(2);
        let mut create = |pixel: [u8; 4], alpha_meaningful, compose| {
            let key = bitmaps
                .create_bitmap_u8(SIZE, SIZE, PixelLayout::RGBA, alpha_meaningful, compose)
                .unwrap();
            let mut bitmap = bitmaps.try_borrow_mut(key).unwrap();
            for row in bitmap.rows_mut() {
                row.as_chunks_mut::<4>().0.fill(pixel);
            }
            drop(bitmap);
            key
        };
        let source = create(source, source_alpha_meaningful, BitmapCompositing::ReplaceSelf);
        let canvas = create(canvas, canvas_alpha_meaningful, BitmapCompositing::BlendWithSelf);

        let source = bitmaps.try_borrow(source).unwrap();
        let mut canvas = bitmaps.try_borrow_mut(canvas).unwrap();
        let params = ScaleAndRenderParams {
            x: 0,
            y: 0,
            w: SIZE,
            h: SIZE,
            sharpen_percent_goal: 0.0,
            interpolation_filter: imageflow_types::Filter::Robidoux,
            scale_in_colorspace: ScalingFloatspace::Linear,
            orientation: Orientation::Identity,
        };
        scale_and_render(&source, &mut canvas, BitmapCompositing::BlendWithSelf, &params).unwrap();
        let row = canvas.row(0).unwrap();
        [row[0], row[1], row[2], row[3]]
    }

    /// Blend a source channel over a canvas channel in linear light, returning sRGB.
    fn expected_over_opaque(source: u8, source_alpha: u8, canvas: u8) -> u8 {
        let alpha = source_alpha as f32 / 255.0;
        let lin = linear_srgb::default::srgb_u8_to_linear(source) * alpha
            + linear_srgb::default::srgb_u8_to_linear(canvas) * (1.0 - alpha);
        (linear_srgb::default::linear_to_srgb(lin).clamp(0.0, 1.0) * 255.0 + 0.5) as u8
    }

    fn assert_close(actual: [u8; 4], expected: [u8; 4]) {
        for (a, e) in actual.iter().zip(expected) {
            assert!(a.abs_diff(e) <= 1, "got {actual:?}, expected {expected:?}");
        }
    }

    #[test]
    fn translucent_source_blends_over_an_opaque_canvas() {
        let gray = expected_over_opaque(128, 128, 0);
        assert_close(composite((HALF_GRAY, true), ([0, 0, 0, 255], true)), [gray, gray, gray, 255]);
    }

    /// A JPEG canvas has no meaningful alpha, and its unused alpha byte can be 0.
    #[test]
    fn canvas_without_meaningful_alpha_is_opaque_whatever_its_alpha_byte() {
        let gray = expected_over_opaque(128, 128, 255);
        assert_close(
            composite((HALF_GRAY, true), ([255, 255, 255, 0], false)),
            [gray, gray, gray, 255],
        );
    }

    #[test]
    fn translucent_source_over_a_transparent_canvas_keeps_its_color_and_alpha() {
        assert_close(composite((HALF_GRAY, true), ([0, 0, 0, 0], true)), HALF_GRAY);
    }

    #[test]
    fn source_without_meaningful_alpha_replaces_the_canvas() {
        assert_close(composite(([10, 20, 30, 0], false), (WHITE, true)), [10, 20, 30, 255]);
    }

    #[test]
    fn negative_ringing_alpha_does_not_corrupt_canvas_or_erase_low_alpha() {
        let src = [-0.15f32, -0.15, -0.15, -0.15, -0.02, -0.02, -0.02, -0.02];
        let mut canvas = [32u8, 48, 80, 255, 255, 40, 10, 1];
        composite_f32_over_srgb_u8(true, &src, &mut canvas, true, true);
        assert_eq!(canvas, [32, 48, 80, 255, 255, 40, 10, 1]);
    }

    #[test]
    fn near_opaque_alpha_254_is_not_snapped_to_255() {
        let src = [0.5f32, 0.5, 0.5, 254.0 / 255.0];
        let mut canvas = [0u8, 0, 0, 0];
        composite_f32_over_srgb_u8(true, &src, &mut canvas, true, true);
        assert_eq!(canvas[3], 254);
    }

    #[test]
    fn oriented_resize_matches_orient_then_resize_all_modes() {
        let (in_w, in_h) = (16u32, 8u32);
        let mut src =
            Bitmap::create_u8(in_w, in_h, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf)
                .unwrap();
        // Asymmetric 4-quadrant pattern with distinct RGB+alpha so any flip/axis bug is obvious.
        for (y, row) in src.rows_mut().enumerate() {
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let r = ((x * 16 + 10) & 255) as u8;
                let g = ((y * 28 + 20) & 255) as u8;
                let b = if x < 8 && y < 4 {
                    240
                } else if x >= 8 && y < 4 {
                    40
                } else if x < 8 {
                    120
                } else {
                    200
                };
                let a = if (x + y).is_multiple_of(3) { 180 } else { 255 };
                *px = [r, g, b, a];
            }
        }

        let orientations = [
            Orientation::FlipH,
            Orientation::Rotate180,
            Orientation::FlipV,
            Orientation::Transpose,
            Orientation::Rotate90,
            Orientation::Transverse,
            Orientation::Rotate270,
        ];
        let modes = [
            BitmapCompositing::ReplaceSelf,
            BitmapCompositing::BlendWithMatte(imageflow_types::Color::Srgb(
                imageflow_types::ColorSrgb::Hex("204060FF".to_owned()),
            )),
            BitmapCompositing::BlendWithSelf,
        ];

        for orient in orientations {
            let (ow, oh) = orient.output_dimensions(in_w, in_h);
            let mut pre_oriented =
                Bitmap::create_u8(ow, oh, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf)
                    .unwrap();
            zenpixels_convert::orient::apply_orientation_into(
                &src.as_pixel_view(),
                orient,
                &mut pre_oriented.as_pixel_view_mut(),
            )
            .unwrap();

            let (dst_w, dst_h) = if orient.swaps_axes() { (4u32, 6u32) } else { (6u32, 4u32) };

            for mode in &modes {
                let mut ref_canvas =
                    Bitmap::create_u8(dst_w, dst_h, PixelLayout::RGBA, true, mode.clone()).unwrap();
                let mut fused_canvas =
                    Bitmap::create_u8(dst_w, dst_h, PixelLayout::RGBA, true, mode.clone()).unwrap();
                if matches!(mode, BitmapCompositing::BlendWithSelf) {
                    let bg = imageflow_types::Color::Srgb(imageflow_types::ColorSrgb::Hex(
                        "804020C0".to_owned(),
                    ));
                    ref_canvas.fill_rect(0, 0, dst_w, dst_h, &bg).unwrap();
                    fused_canvas.fill_rect(0, 0, dst_w, dst_h, &bg).unwrap();
                }

                let ref_params = ScaleAndRenderParams {
                    x: 0,
                    y: 0,
                    w: dst_w,
                    h: dst_h,
                    sharpen_percent_goal: 0.0,
                    interpolation_filter: imageflow_types::Filter::Robidoux,
                    scale_in_colorspace: ScalingFloatspace::Linear,
                    orientation: Orientation::Identity,
                };
                let fused_params = ScaleAndRenderParams { orientation: orient, ..ref_params };

                scale_and_render(&pre_oriented, &mut ref_canvas, mode.clone(), &ref_params)
                    .unwrap();
                scale_and_render(&src, &mut fused_canvas, mode.clone(), &fused_params).unwrap();

                let mut max_diff = 0u8;
                for (r_row, f_row) in ref_canvas.rows().zip(fused_canvas.rows()) {
                    for (&a, &b) in r_row.iter().zip(f_row.iter()) {
                        max_diff = max_diff.max(a.abs_diff(b));
                    }
                }
                assert!(max_diff <= 1, "orient={orient:?} mode={mode:?}: max_diff={max_diff} > 1");
            }
        }
    }
}
