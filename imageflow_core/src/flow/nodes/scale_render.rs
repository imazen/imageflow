use super::internal_prelude::*;
use crate::graphics::scaling::ScaleAndRenderParams;
use imageflow_types::ScalingFloatspace;
use zenpixels::Orientation;

pub static SCALE_2D_RENDER_TO_CANVAS_1D: Scale2dDef = Scale2dDef {};
pub static SCALE: ScaleDef = ScaleDef {};
pub static DRAW_IMAGE_EXACT: DrawImageDef = DrawImageDef {};

pub(crate) struct PlannedResample2D {
    pub bgcolor: s::Color,
    pub blend: Option<s::CompositingMode>,
    pub hints: Option<s::ResampleHints>,
}

/// Evaluate whether `Resample2D` performs real resampling/matting for an
/// (already-oriented) parent frame and return the resolved `DrawImageExact`
/// canvas/blend/hints parameters, or `None` when the node is a no-op.
pub(crate) fn plan_resample2d(
    w: u32,
    h: u32,
    hints: Option<&s::ResampleHints>,
    oriented_parent: FrameInfo,
) -> Option<PlannedResample2D> {
    let resample_when = hints
        .and_then(|h| h.resample_when)
        .unwrap_or(s::ResampleWhen::SizeDiffersOrSharpeningRequested);

    let size_differs = w != oriented_parent.w as u32 || h != oriented_parent.h as u32;
    let downscaling = w < oriented_parent.w as u32 || h < oriented_parent.h as u32;
    let upscaling = w > oriented_parent.w as u32 || h > oriented_parent.h as u32;
    let matte_color = hints.and_then(|h| h.background_color.as_ref());
    let apply_matte = oriented_parent.fmt == PixelFormat::Bgra32
        && matte_color != Some(&s::Color::Transparent)
        && matte_color.is_some();

    let sharpen_percent_raw = hints.and_then(|h| h.sharpen_percent).unwrap_or(0f32);

    let sharpen_percent = match hints.and_then(|h| h.sharpen_when).unwrap_or(s::SharpenWhen::Always)
    {
        imageflow_types::SharpenWhen::Always => sharpen_percent_raw,
        imageflow_types::SharpenWhen::Downscaling if downscaling => sharpen_percent_raw,
        imageflow_types::SharpenWhen::Upscaling if upscaling => sharpen_percent_raw,
        imageflow_types::SharpenWhen::SizeDiffers if size_differs => sharpen_percent_raw,
        _ => 0f32,
    };

    let sharpen_requested = sharpen_percent != 0f32;

    let resample = match resample_when {
        s::ResampleWhen::Always => true,
        s::ResampleWhen::SizeDiffers if size_differs => true,
        s::ResampleWhen::SizeDiffersOrSharpeningRequested if size_differs || sharpen_requested => {
            true
        }
        _ => false,
    };

    if !(resample || apply_matte) {
        return None;
    }

    let bgcolor = hints.and_then(|h| h.background_color.clone()).unwrap_or(s::Color::Transparent);
    let blend = if bgcolor.is_transparent() { Some(s::CompositingMode::Overwrite) } else { None };
    let resolved_hints = Some(s::ResampleHints {
        sharpen_percent: Some(sharpen_percent),
        down_filter: hints.and_then(|h| h.down_filter),
        up_filter: hints.and_then(|h| h.up_filter),
        scaling_colorspace: hints.and_then(|h| h.scaling_colorspace),
        background_color: Some(bgcolor.clone()),
        resample_when: None,
        sharpen_when: hints.and_then(|h| h.sharpen_when),
    });

    Some(PlannedResample2D { bgcolor, blend, hints: resolved_hints })
}

#[derive(Debug, Clone)]
pub struct ScaleDef;
impl NodeDef for ScaleDef {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}
impl NodeDefOneInputExpand for ScaleDef {
    fn fqn(&self) -> &'static str {
        "imazen.scale"
    }
    fn estimate(&self, params: &NodeParams, input: FrameEstimate) -> Result<FrameEstimate> {
        if let NodeParams::Json(s::Node::Resample2D { w, h, .. }) = *params {
            input.map_frame(|info| Ok(FrameInfo { w: w as i32, h: h as i32, fmt: info.fmt }))
        } else {
            Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need Resample2D, got {:?}", params))
        }
    }
    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        params: NodeParams,
        parent: FrameInfo,
    ) -> Result<()> {
        if let NodeParams::Json(s::Node::Resample2D { w, h, hints }) = params {
            if let Some(plan) = plan_resample2d(w, h, hints.as_ref(), parent) {
                let scale2d_params = imageflow_types::Node::Resample2D {
                    w,
                    h,
                    hints: Some(imageflow_types::ResampleHints {
                        resample_when: Some(s::ResampleWhen::Always),
                        ..plan.hints.unwrap()
                    }),
                };

                let canvas_params = s::Node::CreateCanvas {
                    w: w as usize,
                    h: h as usize,
                    format: parent.fmt,
                    color: plan.bgcolor,
                };

                let canvas =
                    ctx.graph.add_node(Node::n(&CREATE_CANVAS, NodeParams::Json(canvas_params)));
                let scale2d = ctx.graph.add_node(Node::n(
                    &SCALE_2D_RENDER_TO_CANVAS_1D,
                    NodeParams::Json(scale2d_params),
                ));
                ctx.graph.add_edge(canvas, scale2d, EdgeKind::Canvas).unwrap();
                ctx.replace_node_with_existing(ix, scale2d);
            } else {
                ctx.delete_node_and_snap_together(ix);
            }
            Ok(())
        } else {
            Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need Resample2D, got {:?}", params))
        }
    }
}

#[derive(Debug, Clone)]
pub struct Scale2dDef;

impl NodeDef for Scale2dDef {
    fn as_one_input_one_canvas_expand(&self) -> Option<&dyn NodeDefOneInputOneCanvasExpand> {
        Some(self)
    }
}
impl NodeDefOneInputOneCanvasExpand for Scale2dDef {
    fn fqn(&self) -> &'static str {
        "imazen.scale_2d_to_canvas"
    }
    fn validate_params(&self, p: &NodeParams) -> Result<()> {
        Ok(())
    }

    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        params: NodeParams,
        input: FrameInfo,
        canvas: FrameInfo,
    ) -> Result<()> {
        if let NodeParams::Json(imageflow_types::Node::Resample2D { w, h, hints }) = params {
            if w != canvas.w as u32 || h != canvas.h as u32 {
                return Err(nerror!(
                    crate::ErrorKind::InvalidNodeParams,
                    "Resample2D target size {}x{} does not match canvas size {}x{}.",
                    w,
                    h,
                    canvas.w,
                    canvas.h
                ));
            }
            if input.fmt.bytes() != 4 || canvas.fmt.bytes() != 4 {
                return Err(nerror!(crate::ErrorKind::InvalidNodeConnections, "Resample2D can only operate on Rgb32 and Rgba32 bitmaps. Input pixel format {:?}. Canvas pixel format {:?}.", input.fmt, canvas.fmt));
            }

            match hints.as_ref().and_then(|h| h.resample_when) {
                Some(s::ResampleWhen::Always) | None => {}
                v => {
                    return Err(nerror!(crate::ErrorKind::InvalidNodeParams, "Resample2D already has a canvas and cannot honor ResampleWhen value {:?}, ", v));
                }
            }

            let bgcolor = hints
                .as_ref()
                .and_then(|h| h.background_color.clone())
                .unwrap_or(s::Color::Transparent);
            let new_params = s::Node::DrawImageExact {
                x: 0,
                y: 0,
                w: canvas.w as u32,
                h: canvas.h as u32,
                blend: if bgcolor.is_transparent() {
                    Some(::imageflow_types::CompositingMode::Overwrite)
                } else {
                    None
                },
                hints: Some(::imageflow_types::ResampleHints {
                    sharpen_percent: hints.as_ref().and_then(|h| h.sharpen_percent),
                    down_filter: hints.as_ref().and_then(|h| h.down_filter),
                    up_filter: hints.as_ref().and_then(|h| h.up_filter),
                    scaling_colorspace: hints.as_ref().and_then(|h| h.scaling_colorspace),
                    background_color: Some(bgcolor),
                    resample_when: None, //We already threw and error if this wasn't none or always
                    sharpen_when: hints.as_ref().and_then(|h| h.sharpen_when),
                }),
            };

            let new_draw_image =
                ctx.graph.add_node(Node::n(&DRAW_IMAGE_EXACT, NodeParams::Json(new_params)));
            ctx.replace_node_with_existing(ix, new_draw_image);
            Ok(())
        } else {
            Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need Resample2D, got {:?}", params))
        }
    }
}

#[derive(Debug, Clone)]
pub struct DrawImageDef;

impl NodeDef for DrawImageDef {
    fn as_one_input_one_canvas(&self) -> Option<&dyn NodeDefOneInputOneCanvas> {
        Some(self)
    }
}

impl NodeDefOneInputOneCanvas for DrawImageDef {
    fn fqn(&self) -> &'static str {
        "imazen.draw_image_to_canvas"
    }
    fn validate_params(&self, p: &NodeParams) -> Result<()> {
        Ok(())
    }

    fn render(
        &self,
        c: &Context,
        canvas_key: BitmapKey,
        input_key: BitmapKey,
        p: &NodeParams,
    ) -> Result<()> {
        let (x, y, w, h, hints, blend, orientation) = match *p {
            NodeParams::Json(s::Node::DrawImageExact { x, y, w, h, ref hints, blend }) => {
                (x, y, w, h, hints.as_ref(), blend, Orientation::Identity)
            }
            NodeParams::Internal(NodeParamsInternal::DrawImageOriented {
                x,
                y,
                w,
                h,
                ref hints,
                blend,
                orientation,
            }) => (x, y, w, h, hints.as_ref(), blend, orientation),
            _ => {
                return Err(nerror!(
                    crate::ErrorKind::NodeParamsMismatch,
                    "Need DrawImageExact, got {:?}",
                    p
                ));
            }
        };

        let bitmaps = c.borrow_bitmaps().map_err(|e| e.track())?;
        let mut canvas_bitmap = bitmaps.try_borrow_mut(canvas_key).map_err(|e| e.track())?;

        let input_bitmap = bitmaps.try_borrow(input_key).map_err(|e| e.track())?;

        if x + w > canvas_bitmap.w() || y + h > canvas_bitmap.h() {
            return Err(nerror!(
                crate::ErrorKind::InvalidNodeParams,
                "DrawImageExact target rect x1={},y1={},w={},h={} does not fit canvas size {}x{}.",
                x,
                y,
                w,
                h,
                canvas_bitmap.w(),
                canvas_bitmap.h()
            ));
        }
        if input_bitmap.bytes_per_pixel() != 4 || canvas_bitmap.bytes_per_pixel() != 4 {
            return Err(nerror!(
                crate::ErrorKind::InvalidNodeConnections,
                "DrawImageExact can only operate on Rgb32 and Rgba32 bitmaps. Input pixel format {:?}. Canvas pixel format {:?}.",
                input_bitmap.frame_info().fmt,
                canvas_bitmap.frame_info().fmt
            ));
        }
        match hints.and_then(|h| h.resample_when) {
            Some(s::ResampleWhen::Always) | None => {}
            v => {
                return Err(nerror!(
                    crate::ErrorKind::InvalidNodeParams,
                    "DrawImageExact already has a canvas and cannot honor ResampleWhen value {:?}, ",
                    v
                ));
            }
        }

        let (oriented_in_w, oriented_in_h) =
            orientation.output_dimensions(input_bitmap.w(), input_bitmap.h());
        let upscaling = w > oriented_in_w || h > oriented_in_h;
        let downscaling = w < oriented_in_w || h < oriented_in_h;
        let size_differs = w != oriented_in_w || h != oriented_in_h;

        let picked_filter = if upscaling {
            hints.and_then(|h| h.up_filter).unwrap_or(s::Filter::Ginseng)
        } else {
            hints.and_then(|h| h.down_filter).unwrap_or(s::Filter::Robidoux)
        };

        if !upscaling && picked_filter == s::Filter::SuperRes {
            return Err(nerror!(
                crate::ErrorKind::InvalidNodeParams,
                "Filter::SuperRes ('sr') is only supported when upscaling (up.filter=sr), not downscaling"
            ));
        }

        let sharpen_percent_raw = hints.and_then(|h| h.sharpen_percent).unwrap_or(0f32);

        let sharpen_percent =
            match hints.and_then(|h| h.sharpen_when).unwrap_or(s::SharpenWhen::Always) {
                imageflow_types::SharpenWhen::Always => sharpen_percent_raw,
                imageflow_types::SharpenWhen::Downscaling if downscaling => sharpen_percent_raw,
                imageflow_types::SharpenWhen::Upscaling if upscaling => sharpen_percent_raw,
                imageflow_types::SharpenWhen::SizeDiffers if size_differs => sharpen_percent_raw,
                _ => 0f32,
            };

        let floatspace =
            hints.and_then(|h| h.scaling_colorspace).unwrap_or(s::ScalingFloatspace::Linear);

        let compose = blend.unwrap_or(::imageflow_types::CompositingMode::Compose)
            == s::CompositingMode::Compose;

        let compositing = canvas_bitmap.resolve_draw_compositing(compose);

        if upscaling && picked_filter == s::Filter::SuperRes {
            return render_with_super_resolution(
                c,
                &input_bitmap,
                &mut canvas_bitmap,
                compositing,
                x,
                y,
                w,
                h,
                sharpen_percent,
                floatspace,
                orientation,
            );
        }

        let scale_and_render = ScaleAndRenderParams {
            x,
            y,
            w,
            interpolation_filter: picked_filter,
            sharpen_percent_goal: sharpen_percent,
            scale_in_colorspace: floatspace,
            h,
            orientation,
        };
        crate::graphics::scaling::scale_and_render(
            &input_bitmap,
            &mut canvas_bitmap,
            compositing,
            &scale_and_render,
        )
        .map_err(|e| e.track())?;

        Ok(())
    }
}

/// Default input megapixel cap for neural super-resolution (`up.filter=sr`).
const DEFAULT_MAX_SR_INPUT_MEGAPIXELS: f32 = 2.0;

#[allow(clippy::too_many_arguments)]
fn render_with_super_resolution(
    c: &Context,
    input_bitmap: &crate::graphics::bitmaps::Bitmap,
    canvas_bitmap: &mut crate::graphics::bitmaps::Bitmap,
    compositing: crate::graphics::bitmaps::BitmapCompositing,
    x: u32,
    y: u32,
    w: u32,
    h: u32,
    sharpen_percent: f32,
    floatspace: ScalingFloatspace,
    orientation: Orientation,
) -> Result<()> {
    #[cfg(not(feature = "zensr"))]
    {
        let _ = (
            c,
            input_bitmap,
            canvas_bitmap,
            compositing,
            x,
            y,
            w,
            h,
            sharpen_percent,
            floatspace,
            orientation,
        );
        return Err(nerror!(
            crate::ErrorKind::CodecDisabledError,
            "Neural super-resolution (up.filter=sr) requires the 'zensr' feature"
        )
        .with_reason("feature_disabled"));
    }

    #[cfg(feature = "zensr")]
    {
        use crate::graphics::bitmaps::{Bitmap, BitmapCompositing};
        use imageflow_types::PixelLayout;
        use std::num::NonZeroUsize;
        use std::sync::OnceLock;

        static UPSCALER_X4: OnceLock<zensr::Upscaler> = OnceLock::new();

        let security = c.current_security();
        let cap_mp = security.max_sr_input_megapixels.unwrap_or(DEFAULT_MAX_SR_INPUT_MEGAPIXELS);
        let in_pixels = u64::from(input_bitmap.w()).saturating_mul(u64::from(input_bitmap.h()));
        let max_pixels =
            if cap_mp <= 0.0 { 0u64 } else { (f64::from(cap_mp) * 1_000_000.0).floor() as u64 };
        if cap_mp <= 0.0 || in_pixels > max_pixels {
            return Err(nerror!(
                crate::ErrorKind::SizeLimitExceeded,
                "Super-resolution input {}x{} ({} px) exceeds max_sr_input_megapixels ({} MP)",
                input_bitmap.w(),
                input_bitmap.h(),
                in_pixels,
                cap_mp
            )
            .with_reason("sr_input_pixels_exceeded"));
        }

        // Orient into upright RGBA8 so the neural SR model sees upright pixels.
        let alpha_meaningful = input_bitmap.alpha_meaningful();
        let oriented_owned: Option<Bitmap> = if orientation.is_identity() {
            None
        } else {
            let (ow, oh) = orientation.output_dimensions(input_bitmap.w(), input_bitmap.h());
            let mut dst = Bitmap::create_u8(
                ow,
                oh,
                PixelLayout::RGBA,
                alpha_meaningful,
                BitmapCompositing::ReplaceSelf,
            )
            .map_err(|e| e.track())?;
            zenpixels_convert::orient::apply_orientation_into(
                &input_bitmap.as_pixel_view(),
                orientation,
                &mut dst.as_pixel_view_mut(),
            )
            .map_err(|e| {
                nerror!(crate::ErrorKind::InternalError, "orient for super-resolution: {}", e)
            })?;
            Some(dst)
        };
        let src_bmp = oriented_owned.as_ref().unwrap_or(input_bitmap);
        let (sw, sh) = (src_bmp.w(), src_bmp.h());

        // Pack RGB channels into a contiguous RGB8 PixelBuf for zensr.
        let mut rgb_buf =
            zenpixels::PixelBuf::new_raw_zeroed(sw, sh, zenpixels::PixelFormat::RGB8_SRGB)
                .map_err(|e| {
                    nerror!(
                        crate::ErrorKind::AllocationFailed,
                        "allocate RGB8 buffer for super-resolution: {}",
                        e
                    )
                })?;
        {
            let mut rgb_view = rgb_buf.as_view_mut();
            for (src_row, dst_row) in src_bmp.rows().zip(rgb_view.rows_mut()) {
                for (px, out) in
                    src_row.as_chunks::<4>().0.iter().zip(dst_row.as_chunks_mut::<3>().0)
                {
                    *out = [px[0], px[1], px[2]];
                }
            }
        }

        let mut limits = zensr::Limits::new();
        let parallelism = match security.max_threads {
            Some(1) => {
                limits = limits.with_max_threads(1);
                zensr::Parallelism::Single
            }
            Some(n) if n > 1 => {
                let nz = NonZeroUsize::new(n as usize).unwrap();
                limits = limits.with_max_threads(n as usize);
                zensr::Parallelism::Fixed(nz)
            }
            _ => zensr::Parallelism::Auto,
        };
        if let Some(ceiling) = security.mem_budget_policy.as_ref().and_then(|p| p.byte_ceiling()) {
            limits = limits.with_max_bytes(ceiling);
        }

        let stop = c.cancellation_token();
        let upscaler = UPSCALER_X4.get_or_init(zensr::Upscaler::x4);
        let sr_rgb = upscaler
            .upscale(&rgb_buf.as_view())
            .parallelism(parallelism)
            .limits(limits)
            .stop(&stop)
            .run()
            .map_err(|err| match err.error() {
                zensr::RestoreError::Stopped(zc::how_far::StopReason::TimedOut) => {
                    nerror!(
                        crate::ErrorKind::OperationTimedOut,
                        "super-resolution timed out: {}",
                        err
                    )
                }
                zensr::RestoreError::Stopped(_) => {
                    nerror!(
                        crate::ErrorKind::OperationCancelled,
                        "super-resolution cancelled: {}",
                        err
                    )
                }
                zensr::RestoreError::LimitExceeded { .. } => {
                    nerror!(
                        crate::ErrorKind::SizeLimitExceeded,
                        "super-resolution limit exceeded: {}",
                        err
                    )
                }
                zensr::RestoreError::OutOfMemory { .. } => {
                    nerror!(
                        crate::ErrorKind::AllocationFailed,
                        "super-resolution allocation failed: {}",
                        err
                    )
                }
                _ => nerror!(crate::ErrorKind::InternalError, "super-resolution failed: {}", err),
            })?;

        let (sr_w, sr_h) = (sr_rgb.width(), sr_rgb.height());
        let mut sr_bitmap = Bitmap::create_u8(
            sr_w,
            sr_h,
            PixelLayout::RGBA,
            alpha_meaningful,
            BitmapCompositing::ReplaceSelf,
        )
        .map_err(|e| e.track())?;

        // If source has meaningful alpha, upscale RGBA 4x with Ginseng first to obtain
        // a high-quality 4x alpha plane, then overwrite RGB with the SR RGB output.
        if alpha_meaningful {
            let alpha_params = ScaleAndRenderParams {
                x: 0,
                y: 0,
                w: sr_w,
                h: sr_h,
                sharpen_percent_goal: 0.0,
                interpolation_filter: s::Filter::Ginseng,
                scale_in_colorspace: floatspace,
                orientation: Orientation::Identity,
            };
            crate::graphics::scaling::scale_and_render(
                src_bmp,
                &mut sr_bitmap,
                BitmapCompositing::ReplaceSelf,
                &alpha_params,
            )
            .map_err(|e| e.track())?;
        }

        {
            let sr_view = sr_rgb.as_view();
            for (src_row, dst_row) in sr_view.rows().zip(sr_bitmap.rows_mut()) {
                if alpha_meaningful {
                    for (in_px, out_px) in
                        src_row.as_chunks::<3>().0.iter().zip(dst_row.as_chunks_mut::<4>().0)
                    {
                        out_px[0] = in_px[0];
                        out_px[1] = in_px[1];
                        out_px[2] = in_px[2];
                    }
                } else {
                    for (in_px, out_px) in
                        src_row.as_chunks::<3>().0.iter().zip(dst_row.as_chunks_mut::<4>().0)
                    {
                        *out_px = [in_px[0], in_px[1], in_px[2], 255];
                    }
                }
            }
        }

        let final_filter =
            if w < sr_w || h < sr_h { s::Filter::Robidoux } else { s::Filter::Ginseng };
        let final_params = ScaleAndRenderParams {
            x,
            y,
            w,
            h,
            interpolation_filter: final_filter,
            sharpen_percent_goal: sharpen_percent,
            scale_in_colorspace: floatspace,
            orientation: Orientation::Identity,
        };
        crate::graphics::scaling::scale_and_render(
            &sr_bitmap,
            canvas_bitmap,
            compositing,
            &final_params,
        )
        .map_err(|e| e.track())?;
        Ok(())
    }
}
