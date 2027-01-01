use super::ZenEncoder;
use crate::codecs::zen_decoder::{check_stage_memory, map_codec_error, run_pooled};
use crate::io::IoProxy;
use crate::{ErrorKind, FlowError, Result};
use std::io::Write;
use zc::encode::{DynEncodeJob, EncodeDeclaration};
use zenpixels_convert::compact::CompactionReport;
use zenpixels_convert::{AlphaPolicy, ConvertPolicy, RowPlan};

/// Default strip height for streaming `RowPlan` matte compositing / row-push encoding.
/// At 4000 px wide × 3 bpp, 32 rows is ~384 KiB (vs 48 MiB for a 12 MP 4bpp copy).
pub(super) const ENCODE_STREAM_STRIP_ROWS: usize = 32;

/// Convert an opaque `imageflow_types::Color` matte to `(linear_color, is_grayscale)`.
/// Returns `Ok(None)` for semi-transparent mattes (`alpha < 255`), which retain output alpha
/// and use `bitmaps::apply_matte_rgba_bytes` instead.
pub(super) fn opaque_matte_to_zenpixels_color(
    matte: &imageflow_types::Color,
) -> Result<Option<(zenpixels::Color, bool)>> {
    let rgba = matte.to_color_32().map_err(|e| FlowError::from(e).at(here!()))?.to_rgba8();
    if rgba.a < 255 {
        return Ok(None);
    }
    let is_gray = rgba.r == rgba.g && rgba.g == rgba.b;
    Ok(Some((
        zenpixels::Color::linear(
            [
                linear_srgb::iec::srgb_to_linear(f32::from(rgba.r) / 255.0),
                linear_srgb::iec::srgb_to_linear(f32::from(rgba.g) / 255.0),
                linear_srgb::iec::srgb_to_linear(f32::from(rgba.b) / 255.0),
            ],
            zenpixels::Primaries::Bt709,
        ),
        is_gray,
    )))
}

/// Build a `zenpixels_convert::RowPlan` for streaming encoder pixel adaptation / linear-light
/// opaque matte compositing from an explicit source `PixelFormat`.
pub(super) fn build_encode_row_plan(
    src_fmt: zenpixels::PixelFormat,
    apply_matte_now: bool,
    opaque_matte: Option<zenpixels::Color>,
    dst_fmt: zenpixels::PixelFormat,
) -> Result<RowPlan> {
    let alpha_policy = if let Some(c) = opaque_matte
        && apply_matte_now
    {
        AlphaPolicy::CompositeOnto(c)
    } else {
        AlphaPolicy::DiscardUnchecked
    };
    let policy = ConvertPolicy::codec_fit().with_alpha(alpha_policy);
    RowPlan::build(src_fmt, dst_fmt, &policy, None)
        .map_err(|e| FlowError::from_at_error(ErrorKind::ImageEncodingError, "encode row plan", &e))
}

/// Stream rows through a compiled `RowPlan` into a `zencodec` `DynRowEncoder`,
/// avoiding any full-frame intermediate pixel buffer in imageflow and writing
/// streamed output directly into `io` when `io` is file/writer-backed.
#[allow(clippy::too_many_arguments)]
pub(super) fn encode_streaming_via_row_encoder(
    job: Box<dyn DynEncodeJob>,
    src: &[u8],
    w: u32,
    h: u32,
    src_stride: usize,
    src_fmt: zenpixels::PixelFormat,
    decl_fmt: zenpixels::PixelFormat,
    row_plan: RowPlan,
    max_threads: Option<u32>,
    ext: &str,
    io: &mut IoProxy,
    reserve_hint: usize,
) -> Result<()> {
    let decl = EncodeDeclaration::new(w, h, decl_fmt.clone());
    let mut row_enc = job.into_row_encoder(&decl).map_err(|e| {
        map_codec_error(ErrorKind::ImageEncodingError, &format!("{ext} row encoder create"), &*e)
    })?;
    let w_usize = w as usize;
    let h_usize = h as usize;
    let src_bpp = src_fmt.bytes_per_pixel();
    let src_row_bytes = w_usize.checked_mul(src_bpp).ok_or_else(|| err_oom!())?;
    let dst_bpp = decl_fmt.bytes_per_pixel();
    let dst_stride = w_usize.checked_mul(dst_bpp).ok_or_else(|| err_oom!())?;
    let strip_rows = match row_enc.preferred_strip_height() {
        0 | 1 => ENCODE_STREAM_STRIP_ROWS,
        s => (s as usize).clamp(16, 64),
    }
    .min(h_usize)
    .max(1);

    let is_identity = row_plan.is_identity();
    let mut strip_buf = Vec::new();
    if !is_identity {
        let strip_cap = strip_rows.checked_mul(dst_stride).ok_or_else(|| err_oom!())?;
        strip_buf.try_reserve_exact(strip_cap).map_err(|_| err_oom!())?;
        strip_buf.resize(strip_cap, 0);
    }

    let direct_write = !io.can_swap_output();
    run_pooled(max_threads, move || {
        let mut out = Vec::new();
        if !direct_write && reserve_hint > 0 {
            out.try_reserve_exact(reserve_hint).map_err(|_| err_oom!())?;
        }
        for y0 in (0..h_usize).step_by(strip_rows) {
            let chunk_h = (h_usize - y0).min(strip_rows);
            let view = if is_identity {
                let start = y0 * src_stride;
                let end = ((y0 + chunk_h - 1) * src_stride + src_row_bytes).min(src.len());
                zenpixels::PixelView::new(
                    &src[start..end],
                    w,
                    chunk_h as u32,
                    src_stride,
                    decl_fmt.clone(),
                )
                .map_err(|e| {
                    FlowError::from_at_error(ErrorKind::ImageEncodingError, "pixel view", &e)
                })?
            } else {
                for dy in 0..chunk_h {
                    let s = (y0 + dy) * src_stride;
                    let d = dy * dst_stride;
                    row_plan
                        .convert_row(
                            &src[s..s + src_row_bytes],
                            &mut strip_buf[d..d + dst_stride],
                            w,
                        )
                        .map_err(|e| {
                            FlowError::from_at_error(
                                ErrorKind::ImageEncodingError,
                                "row convert",
                                &e,
                            )
                        })?;
                }
                zenpixels::PixelView::new(
                    &strip_buf[..chunk_h * dst_stride],
                    w,
                    chunk_h as u32,
                    dst_stride,
                    decl_fmt.clone(),
                )
                .map_err(|e| {
                    FlowError::from_at_error(ErrorKind::ImageEncodingError, "pixel view", &e)
                })?
            };
            row_enc.push_rows(view).map_err(|e| {
                map_codec_error(ErrorKind::ImageEncodingError, &format!("{ext} row encode"), &*e)
            })?;
            if direct_write {
                let pending = row_enc.pending_output();
                if !pending.is_empty() {
                    let n = pending.len();
                    io.write_all(pending).map_err(|e| FlowError::from_encoder(e).at(here!()))?;
                    row_enc.consume_output(n);
                }
            } else {
                row_enc.take_output(&mut out);
            }
        }
        let final_out = row_enc.finish().map_err(|e| {
            map_codec_error(ErrorKind::ImageEncodingError, &format!("{ext} row finish"), &*e)
        })?;
        if direct_write {
            if !final_out.data().is_empty() {
                io.write_all(final_out.data())
                    .map_err(|e| FlowError::from_encoder(e).at(here!()))?;
            }
        } else if out.is_empty() {
            io.swap_output_vec(final_out.into_vec());
        } else {
            out.extend_from_slice(final_out.data());
            io.swap_output_vec(out);
        }
        Ok(())
    })
}

/// Copy packed rows from a strided 4bpp RGBA/RGBX slice into a private buffer
/// using fallible reservation so allocation failure reports OOM cleanly.
pub(super) fn copy_packed_4bpp(
    src: &[u8],
    w: usize,
    h: usize,
    src_stride: usize,
) -> Result<Vec<u8>> {
    let row_bytes = w.checked_mul(4).ok_or_else(|| err_oom!())?;
    let total = row_bytes.checked_mul(h).ok_or_else(|| err_oom!())?;
    let mut out = Vec::new();
    out.try_reserve_exact(total).map_err(|_| err_oom!())?;
    if src_stride == row_bytes {
        out.extend_from_slice(&src[..total]);
    } else {
        for y in 0..h {
            let s = y * src_stride;
            out.extend_from_slice(&src[s..s + row_bytes]);
        }
    }
    Ok(out)
}

/// Encode-stage memory budget check that accounts for any private pixel buffer
/// copy (`extra_copy_bytes`) in addition to the codec estimate and source frame.
pub(super) fn check_encode_stage_memory(
    policy: &imageflow_types::MemBudgetPolicy,
    codec_est: &zc::estimate::ResourceEstimate,
    w: u32,
    h: u32,
    extra_copy_bytes: u64,
) -> std::result::Result<(), (&'static str, u64, u64)> {
    let buffer_bytes =
        (w as u64).saturating_mul(h as u64).saturating_mul(4).saturating_add(extra_copy_bytes);
    let codec_avg = codec_est.peak_memory_bytes_est().unwrap_or(0);
    let codec_max = codec_est.peak_memory_bytes_max().unwrap_or(codec_avg);
    let peak_avg = codec_avg.saturating_add(buffer_bytes);
    let peak_max = codec_max.saturating_add(buffer_bytes);
    match policy.check_estimates(peak_avg, peak_max) {
        Some(v) => Err(v),
        None => Ok(()),
    }
}

/// Predict the private copy bytes `prepare_encoder_pixels` / streaming row
/// encode will allocate so the encode memory-budget gate can reject before
/// allocating.
#[allow(clippy::too_many_arguments)]
pub(super) fn predicted_prepare_copy_bytes(
    w: u32,
    h: u32,
    actual_has_alpha: bool,
    matte: Option<&imageflow_types::Color>,
    force_rgb24: bool,
    effective_grayscale: bool,
    use_rgba: bool,
    use_rgbx: bool,
    use_rgb8: bool,
    use_gray8: bool,
    use_graya8: bool,
    native_alpha: bool,
    can_stream_rows: bool,
    prefer_streaming: bool,
) -> u64 {
    let px = (w as u64).saturating_mul(h as u64);
    let apply_matte_now = matte.is_some() && actual_has_alpha;
    let matte_is_opaque = matte.is_some_and(|m| m.is_opaque());
    let effective_alpha_meaningful = if force_rgb24 {
        false
    } else if let Some(m) = matte {
        if actual_has_alpha {
            !m.is_opaque()
        } else {
            false
        }
    } else {
        actual_has_alpha
    };
    let make_opaque = !effective_alpha_meaningful;
    let needs_alpha_fill = make_opaque && native_alpha && !force_rgb24;
    let wants_gray8 = effective_grayscale && make_opaque && use_gray8;
    let wants_graya8 = effective_grayscale && !make_opaque && use_graya8;

    if !prefer_streaming && !wants_gray8 && !wants_graya8 {
        if !apply_matte_now && make_opaque && use_rgbx {
            return 0;
        }
        if !apply_matte_now && !force_rgb24 && use_rgba && !needs_alpha_fill {
            return 0;
        }
    }

    let dst_bpp: u64 = if wants_gray8 {
        1
    } else if wants_graya8 {
        2
    } else if force_rgb24 || (make_opaque && use_rgb8) {
        3
    } else {
        4
    };
    if can_stream_rows && (!apply_matte_now || matte_is_opaque) {
        // Streaming RGBA8 -> RGBA8 without matte is identity (0 strip copy).
        if !apply_matte_now
            && !force_rgb24
            && !wants_gray8
            && !wants_graya8
            && dst_bpp == 4
            && use_rgba
            && !needs_alpha_fill
        {
            return 0;
        }
        let strip_rows = (h as u64).clamp(1, ENCODE_STREAM_STRIP_ROWS as u64);
        return strip_rows.saturating_mul(w as u64).saturating_mul(dst_bpp);
    }
    px.saturating_mul(dst_bpp)
}

/// Prepare RGBA/RGBX/BGRA/RGB24 pixel bytes without mutating the shared `Bitmap`.
///
/// Zero-copy borrows `src` whenever:
/// - no matte compositing is needed and the output is opaque with `use_rgbx`
///   (`PixelFormat::RGBX8_SRGB`), OR
/// - no matte compositing or channel swizzle is needed and alpha either stays
///   meaningful, is ignored (`!native_alpha`), or is already all `0xFF`.
///
/// Otherwise converts through `zenpixels_convert::RowPlan` (`AlphaPolicy::CompositeOnto`
/// for opaque mattes, producing compact 3bpp `RGB8_SRGB` when `use_rgb8` or `force_rgb24`)
/// or falls back to `blend::apply_matte_rgba_bytes` for semi-transparent mattes (`alpha < 255`),
/// always writing into a private `Vec<u8>` so sibling encoders see the untouched source bitmap.
#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_encoder_pixels<'a>(
    src: &'a [u8],
    w: u32,
    h: u32,
    src_stride: usize,
    src_alpha_meaningful: bool,
    matte: Option<&imageflow_types::Color>,
    force_rgb24: bool,
    use_rgba: bool,
    use_rgbx: bool,
    use_rgb8: bool,
    native_alpha: bool,
) -> Result<(std::borrow::Cow<'a, [u8]>, usize, zenpixels::PixelFormat)> {
    let apply_matte_now = matte.is_some() && src_alpha_meaningful;
    let opaque_matte = if apply_matte_now {
        opaque_matte_to_zenpixels_color(matte.unwrap())?.map(|(c, _)| c)
    } else {
        None
    };
    let effective_alpha_meaningful = if force_rgb24 {
        false
    } else if let Some(m) = matte {
        if src_alpha_meaningful {
            !m.is_opaque()
        } else {
            false
        }
    } else {
        src_alpha_meaningful
    };
    let make_opaque = !effective_alpha_meaningful;
    let needs_alpha_fill = make_opaque && native_alpha && !force_rgb24;

    if !apply_matte_now && make_opaque && use_rgbx {
        return Ok((
            std::borrow::Cow::Borrowed(src),
            src_stride,
            zenpixels::PixelFormat::RGBX8_SRGB,
        ));
    }

    if !apply_matte_now
        && !force_rgb24
        && use_rgba
        && (!needs_alpha_fill
            || zenpixels::PixelView::new(src, w, h, src_stride, zenpixels::PixelFormat::RGBA8_SRGB)
                .ok()
                .map(|v| CompactionReport::measure(&v))
                .is_some_and(|r| r.requires_alpha() == Some(false)))
    {
        return Ok((
            std::borrow::Cow::Borrowed(src),
            src_stride,
            zenpixels::PixelFormat::RGBA8_SRGB,
        ));
    }

    let w_usize = w as usize;
    let h_usize = h as usize;

    // Opaque matte (or force_rgb24 without semi-transparent matte) routes through
    // zenpixels-convert RowPlan with linear-light AlphaPolicy::CompositeOnto.
    if opaque_matte.is_some() || (force_rgb24 && !apply_matte_now) {
        let (plan_dst_fmt, out_fmt, dst_bpp) = if force_rgb24 || (make_opaque && use_rgb8) {
            (zenpixels::PixelFormat::RGB8_SRGB, zenpixels::PixelFormat::RGB8_SRGB, 3usize)
        } else if use_rgba {
            let opaque_rgba = zenpixels::PixelFormat::new(
                zenpixels::SampleLayout::RGBA8,
                zenpixels::ColorSpace::SRGB.with_alpha(zenpixels::AlphaMode::Opaque),
            )
            .map_err(|e| {
                FlowError::from_at_error(ErrorKind::ImageEncodingError, "opaque rgba format", &e)
            })?;
            let out_fmt = if make_opaque && use_rgbx {
                zenpixels::PixelFormat::RGBX8_SRGB
            } else {
                zenpixels::PixelFormat::RGBA8_SRGB
            };
            (opaque_rgba, out_fmt, 4usize)
        } else {
            let opaque_bgra = zenpixels::PixelFormat::new(
                zenpixels::SampleLayout::BGRA8,
                zenpixels::ColorSpace::SRGB.with_alpha(zenpixels::AlphaMode::Opaque),
            )
            .map_err(|e| {
                FlowError::from_at_error(ErrorKind::ImageEncodingError, "opaque bgra format", &e)
            })?;
            (opaque_bgra, zenpixels::PixelFormat::BGRA8_SRGB, 4usize)
        };

        let plan_src_fmt = if src_alpha_meaningful {
            zenpixels::PixelFormat::RGBA8_SRGB
        } else {
            zenpixels::PixelFormat::RGBX8_SRGB
        };
        let row_plan =
            build_encode_row_plan(plan_src_fmt, apply_matte_now, opaque_matte, plan_dst_fmt)?;
        let src_row_bytes = w_usize.checked_mul(4).ok_or_else(|| err_oom!())?;
        let dst_stride = w_usize.checked_mul(dst_bpp).ok_or_else(|| err_oom!())?;
        let total = dst_stride.checked_mul(h_usize).ok_or_else(|| err_oom!())?;
        let mut owned = Vec::new();
        owned.try_reserve_exact(total).map_err(|_| err_oom!())?;
        owned.resize(total, 0);
        for y in 0..h_usize {
            let s = y * src_stride;
            let d = y * dst_stride;
            row_plan
                .convert_row(&src[s..s + src_row_bytes], &mut owned[d..d + dst_stride], w)
                .map_err(|e| {
                    FlowError::from_at_error(ErrorKind::ImageEncodingError, "row convert", &e)
                })?;
        }
        return Ok((std::borrow::Cow::Owned(owned), dst_stride, out_fmt));
    }

    // Semi-transparent matte (matte.a < 255) or non-matte alpha-fill / BGRA swizzle fallback.
    let mut owned = copy_packed_4bpp(src, w_usize, h_usize, src_stride)?;
    let stride = w_usize * 4;
    if apply_matte_now {
        crate::graphics::bitmaps::apply_matte_rgba_bytes(&mut owned, matte.unwrap().clone())
            .map_err(|e| e.at(here!()))?;
    }
    if force_rgb24 {
        let rgb_stride = w_usize.checked_mul(3).ok_or_else(|| err_oom!())?;
        let rgb_total = rgb_stride.checked_mul(h_usize).ok_or_else(|| err_oom!())?;
        let mut rgb = Vec::new();
        rgb.try_reserve_exact(rgb_total).map_err(|_| err_oom!())?;
        rgb.resize(rgb_total, 0);
        garb::bytes::rgba_to_rgb_strided(&owned, &mut rgb, w_usize, h_usize, stride, rgb_stride)
            .map_err(|e| nerror!(ErrorKind::ImageEncodingError, "rgba_to_rgb failed: {:?}", e))?;
        return Ok((std::borrow::Cow::Owned(rgb), rgb_stride, zenpixels::PixelFormat::RGB8_SRGB));
    }
    let fmt = if use_rgba {
        if needs_alpha_fill {
            let _ = garb::bytes::fill_alpha_rgba_strided(&mut owned, w_usize, h_usize, stride);
        }
        if make_opaque && use_rgbx {
            zenpixels::PixelFormat::RGBX8_SRGB
        } else {
            zenpixels::PixelFormat::RGBA8_SRGB
        }
    } else {
        let _ = garb::bytes::rgba_to_bgra_inplace_strided(&mut owned, w_usize, h_usize, stride);
        if needs_alpha_fill {
            let _ = garb::bytes::fill_alpha_bgra_strided(&mut owned, w_usize, h_usize, stride);
        }
        zenpixels::PixelFormat::BGRA8_SRGB
    };
    Ok((std::borrow::Cow::Owned(owned), stride, fmt))
}
