#![cfg(feature = "zen-codecs")]

use super::evalchroma::evalchroma_matted_subsampling;
use super::streaming::{
    build_encode_row_plan, check_encode_stage_memory, copy_packed_4bpp,
    encode_streaming_via_row_encoder, opaque_matte_to_zenpixels_color,
    predicted_prepare_copy_bytes, prepare_encoder_pixels, ENCODE_STREAM_STRIP_ROWS,
};
use super::ZenEncoder;
use crate::codecs::s::EncodeResult;
use crate::codecs::zen_decoder::{encode_limits_capped, map_codec_error, run_pooled};
use crate::graphics::bitmaps::BitmapKey;
use crate::{Context, ErrorKind, FlowError, Result};
use imageflow_types::PixelFormat;
use std::io::Write;
use zc::encode::{DynEncoderConfig, Fidelity};
use zc::how_far::StopOnly;
use zc::SharedPulse;
use zenpixels_convert::compact::CompactionReport;

impl ZenEncoder {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn write_native_jpeg(
        &mut self,
        c: &Context,
        bitmap_key: BitmapKey,
        quality: zenjpeg::encoder::Quality,
        evalchroma_quality: Option<f32>,
        default_subsampling: zenjpeg::encoder::ChromaSubsampling,
        classic_annex_k_quality: Option<u8>,
        auto_optimize: bool,
        optimize_huffman: Option<bool>,
        progressive: bool,
    ) -> Result<EncodeResult> {
        // ── Native JPEG path ──
        let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
        let bitmap = bitmaps.try_borrow(bitmap_key).map_err(|e| e.at(here!()))?;
        let src_alpha_meaningful = bitmap.alpha_meaningful();

        let w = bitmap.w() as usize;
        let h = bitmap.h() as usize;
        let (src_slice, src_stride) = bitmap.as_strided();
        let src_fmt = bitmap.pixel_format().map_err(|e| e.at(here!()))?;

        let mut needs_matte_copy = src_alpha_meaningful && src_fmt == PixelFormat::Bgra32;
        if needs_matte_copy {
            let stop = c.cancellation_token();
            let pulse = StopOnly::borrowed(&stop);
            let report =
                CompactionReport::measure_with_pulse(&bitmap.as_pixel_view(), Some(&pulse))
                    .map_err(|e| {
                        FlowError::from_at_error(
                            ErrorKind::ImageEncodingError,
                            "compaction scan",
                            &e,
                        )
                    })?;
            if report.requires_alpha() == Some(false) {
                needs_matte_copy = false;
            }
        }
        let default_white =
            imageflow_types::Color::Srgb(imageflow_types::ColorSrgb::Hex("FFFFFFFF".to_owned()));
        let matte_color = self.matte.as_ref().unwrap_or(&default_white);
        let stream_matte_plan = if needs_matte_copy {
            if let Some((zpc_color, _)) = opaque_matte_to_zenpixels_color(matte_color)? {
                Some(build_encode_row_plan(
                    zenpixels::PixelFormat::RGBA8_SRGB,
                    true,
                    Some(zpc_color),
                    zenpixels::PixelFormat::RGB8_SRGB,
                )?)
            } else {
                None
            }
        } else {
            None
        };
        let extra_copy_bytes = if stream_matte_plan.is_some() {
            (h.min(ENCODE_STREAM_STRIP_ROWS) as u64).saturating_mul(w as u64).saturating_mul(3)
        } else if needs_matte_copy {
            (w as u64).saturating_mul(h as u64).saturating_mul(4)
        } else {
            0
        };
        if let Some(policy) = c.current_security().mem_budget_policy.as_ref() {
            let est = zc::estimate::ResourceEstimate::unknown();
            if let Err((name, limit, actual)) =
                check_encode_stage_memory(policy, &est, w as u32, h as u32, extra_copy_bytes)
            {
                return Err(nerror!(
                    ErrorKind::ImageEncodingError,
                    "encode memory budget {} exceeded: estimated {} bytes >= limit {} bytes",
                    name,
                    actual,
                    limit
                ));
            }
        }

        // Fallback full-frame copy only for semi-transparent mattes (matte.a < 255).
        let private_matted: Option<Vec<u8>> = if needs_matte_copy && stream_matte_plan.is_none() {
            let mut owned = copy_packed_4bpp(src_slice, w, h, src_stride)?;
            crate::graphics::bitmaps::apply_matte_rgba_bytes(&mut owned, matte_color.clone())
                .map_err(|e| e.at(here!()))?;
            Some(owned)
        } else {
            None
        };

        let row_bytes = w * src_fmt.bytes();
        let packed_ref = private_matted.as_deref();

        let subsampling = if let Some(eval_q) = evalchroma_quality {
            let max_s = evalchroma::PixelSize { cb: (2, 2), cr: (2, 2) };
            let chosen_px_size = if let Some(ref plan) = stream_matte_plan {
                Some(evalchroma_matted_subsampling(
                    src_slice, w, h, src_stride, plan, max_s, eval_q,
                )?)
            } else {
                let eval_pixels = packed_ref.unwrap_or(src_slice);
                let eval_stride = if packed_ref.is_some() { row_bytes } else { src_stride };
                match src_fmt {
                    PixelFormat::Bgra32 | PixelFormat::Bgr32
                        if eval_stride.is_multiple_of(4) && eval_pixels.len().is_multiple_of(4) =>
                    {
                        let px: &[rgb::RGBA8] = bytemuck::cast_slice(eval_pixels);
                        Some(
                            evalchroma::adjust_sampling(
                                imgref::ImgRef::new_stride(px, w, h, eval_stride / 4),
                                max_s,
                                eval_q,
                            )
                            .subsampling,
                        )
                    }
                    PixelFormat::Bgr24
                        if eval_stride.is_multiple_of(3) && eval_pixels.len().is_multiple_of(3) =>
                    {
                        let px: &[rgb::RGB8] = bytemuck::cast_slice(eval_pixels);
                        Some(
                            evalchroma::adjust_sampling(
                                imgref::ImgRef::new_stride(px, w, h, eval_stride / 3),
                                max_s,
                                eval_q,
                            )
                            .subsampling,
                        )
                    }
                    _ => None,
                }
            };
            if let Some(sub) = chosen_px_size {
                let ch_h = sub.cb.0.min(sub.cr.0);
                let ch_v = sub.cb.1.min(sub.cr.1);
                match (ch_h, ch_v) {
                    (1, 1) => zenjpeg::encoder::ChromaSubsampling::None,
                    (2, 1) => zenjpeg::encoder::ChromaSubsampling::HalfHorizontal,
                    (1, 2) => zenjpeg::encoder::ChromaSubsampling::HalfVertical,
                    _ => zenjpeg::encoder::ChromaSubsampling::Quarter,
                }
            } else {
                default_subsampling
            }
        } else {
            default_subsampling
        };

        let mut config = zenjpeg::encoder::EncoderConfig::ycbcr(quality, subsampling);
        if let Some(annex_k_q) = classic_annex_k_quality {
            config = config
                .tables(zenjpeg::encoder::MozjpegTables::generate_ex(
                    annex_k_q,
                    zenjpeg::encoder::QuantTablePreset::JpegAnnexK,
                    true,
                ))
                .aq_enabled(false)
                .deringing(false)
                .auto_optimize(false)
                .huffman(optimize_huffman.unwrap_or(false))
                .progressive(progressive);
        } else {
            config = config.auto_optimize(auto_optimize).progressive(progressive);
            if let Some(h) = optimize_huffman {
                config = config.huffman(h);
            }
        }

        let pixel_layout = if stream_matte_plan.is_some() {
            zenjpeg::encoder::PixelLayout::Rgb8Srgb
        } else {
            match src_fmt {
                PixelFormat::Bgra32 => zenjpeg::encoder::PixelLayout::Rgba8Srgb,
                PixelFormat::Bgr32 => zenjpeg::encoder::PixelLayout::Rgbx8Srgb,
                PixelFormat::Bgr24 => zenjpeg::encoder::PixelLayout::Rgb8Srgb,
                PixelFormat::Gray8 => zenjpeg::encoder::PixelLayout::Gray8Srgb,
            }
        };

        if c.current_security().max_threads != Some(1) {
            config = config.parallel(zenjpeg::encoder::ParallelEncoding::Auto);
        }

        #[track_caller]
        fn map_zenjpeg_error(ctx_str: &str, e: &zenjpeg::encoder::Error) -> FlowError {
            let kind = match e.kind() {
                zenjpeg::encoder::ErrorKind::Cancelled(enough::StopReason::TimedOut) => {
                    ErrorKind::OperationTimedOut
                }
                zenjpeg::encoder::ErrorKind::Cancelled(_) => ErrorKind::OperationCancelled,
                _ => ErrorKind::ImageEncodingError,
            };
            FlowError::from_at_error(kind, ctx_str, e.inner())
        }

        // Run both `push_packed` (where zenjpeg parallelizes trellis
        // quantization) and `finish()` inside one `max_threads`-sized pool.
        let stop = c.cancellation_token();
        let jpeg_bytes = run_pooled(c.current_security().max_threads, move || {
            let mut encoder =
                config.encode_from_bytes(w as u32, h as u32, pixel_layout).map_err(|e| {
                    FlowError::from_at_error(
                        ErrorKind::ImageEncodingError,
                        "zenjpeg config",
                        e.inner(),
                    )
                })?;
            if let Some(plan) = stream_matte_plan {
                let strip_rows = h.clamp(1, ENCODE_STREAM_STRIP_ROWS);
                let rgb_stride = w.checked_mul(3).ok_or_else(|| err_oom!())?;
                let strip_cap = strip_rows.checked_mul(rgb_stride).ok_or_else(|| err_oom!())?;
                let mut strip_buf = Vec::new();
                strip_buf.try_reserve_exact(strip_cap).map_err(|_| err_oom!())?;
                strip_buf.resize(strip_cap, 0);
                let src_row_bytes = w.checked_mul(4).ok_or_else(|| err_oom!())?;
                for y0 in (0..h).step_by(strip_rows) {
                    let chunk_h = (h - y0).min(strip_rows);
                    for dy in 0..chunk_h {
                        let s = (y0 + dy) * src_stride;
                        let d = dy * rgb_stride;
                        plan.convert_row(
                            &src_slice[s..s + src_row_bytes],
                            &mut strip_buf[d..d + rgb_stride],
                            w as u32,
                        )
                        .map_err(|e| {
                            FlowError::from_at_error(
                                ErrorKind::ImageEncodingError,
                                "zenjpeg matte convert",
                                &e,
                            )
                        })?;
                    }
                    encoder
                        .push_packed(&strip_buf[..chunk_h * rgb_stride], &stop)
                        .map_err(|e| map_zenjpeg_error("zenjpeg encode", &e))?;
                }
            } else if let Some(packed) = packed_ref {
                encoder
                    .push_packed(packed, &stop)
                    .map_err(|e| map_zenjpeg_error("zenjpeg encode", &e))?;
            } else if row_bytes == src_stride {
                encoder
                    .push_packed(&src_slice[..row_bytes * h], &stop)
                    .map_err(|e| map_zenjpeg_error("zenjpeg encode", &e))?;
            } else {
                for y in 0..h {
                    let start = y * src_stride;
                    encoder
                        .push_packed(&src_slice[start..start + row_bytes], &stop)
                        .map_err(|e| map_zenjpeg_error("zenjpeg encode", &e))?;
                }
            }
            encoder.finish().map_err(|e| map_zenjpeg_error("zenjpeg finish", &e))
        })?;

        if self.io.can_swap_output() {
            self.io.swap_output_vec(jpeg_bytes);
        } else {
            self.io.write_all(&jpeg_bytes).map_err(|e| FlowError::from_encoder(e).at(here!()))?;
        }

        Ok(EncodeResult {
            w: bitmap.w_i32(),
            h: bitmap.h_i32(),
            io_id: self.io.io_id(),
            bytes: ::imageflow_types::ResultBytes::Elsewhere,
            preferred_extension: "jpg".to_owned(),
            preferred_mime_type: "image/jpeg".to_owned(),
        })
    }

    pub(super) fn write_mozjpeg_rs(
        &mut self,
        c: &Context,
        bitmap_key: BitmapKey,
        quality: u8,
        progressive: bool,
    ) -> Result<EncodeResult> {
        use zc::encode::EncoderConfig as _;

        let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
        let bitmap = bitmaps.try_borrow(bitmap_key).map_err(|e| e.at(here!()))?;
        let src_alpha_meaningful = bitmap.alpha_meaningful();
        let (w, h) = (bitmap.w(), bitmap.h());
        let (src_slice, src_stride) = bitmap.as_strided();

        let actual_has_alpha = if src_alpha_meaningful {
            let stop = c.cancellation_token();
            let pulse = StopOnly::borrowed(&stop);
            let report =
                CompactionReport::measure_with_pulse(&bitmap.as_pixel_view(), Some(&pulse))
                    .map_err(|e| {
                        FlowError::from_at_error(
                            ErrorKind::ImageEncodingError,
                            "compaction scan",
                            &e,
                        )
                    })?;
            report.requires_alpha().unwrap_or(true)
        } else {
            false
        };

        let effort = if progressive { 2 } else { 1 };
        let base_config = mozjpeg_rs::MozjpegEncoderConfig::new()
            .with_fidelity(Fidelity::codec_quality(f32::from(quality)))
            .with_generic_effort(effort);

        let stream_matte_plan = if actual_has_alpha {
            if let Some(m) = self.matte.as_ref()
                && let Some((zpc_color, _)) = opaque_matte_to_zenpixels_color(m)?
            {
                Some(build_encode_row_plan(
                    zenpixels::PixelFormat::RGBA8_SRGB,
                    true,
                    Some(zpc_color),
                    zenpixels::PixelFormat::RGB8_SRGB,
                )?)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(policy) = c.current_security().mem_budget_policy.as_ref() {
            let chars = zc::estimate::ImageCharacteristics::new(
                w,
                h,
                if stream_matte_plan.is_some() {
                    zenpixels::PixelFormat::RGB8_SRGB
                } else {
                    zenpixels::PixelFormat::RGBA8_SRGB
                },
            );
            let mut env = zc::estimate::ComputeEnvironment::host();
            if let Some(n) = c.current_security().max_threads {
                env = env.with_cores(n as usize);
            }
            let est = DynEncoderConfig::estimate_encode_resources(&base_config, &chars, &env);
            let copy_bytes = predicted_prepare_copy_bytes(
                w,
                h,
                actual_has_alpha,
                self.matte.as_ref(),
                false,
                false,
                true,
                true,
                true,
                false,
                false,
                false,
                true,
                false,
            );
            if let Err((name, limit, actual)) =
                check_encode_stage_memory(policy, &est, w, h, copy_bytes)
            {
                return Err(nerror!(
                    ErrorKind::ImageEncodingError,
                    "encode memory budget {} exceeded: estimated {} bytes >= limit {} bytes",
                    name,
                    actual,
                    limit
                ));
            }
        }

        if let Some(row_plan) = stream_matte_plan {
            let sub = evalchroma_matted_subsampling(
                src_slice,
                w as usize,
                h as usize,
                src_stride,
                &row_plan,
                evalchroma::PixelSize { cb: (2, 2), cr: (2, 2) },
                f32::from(quality),
            )?;
            let ch_h = sub.cb.0.min(sub.cr.0);
            let ch_v = sub.cb.1.min(sub.cr.1);
            let subsampling = match (ch_h, ch_v) {
                (1, 1) => mozjpeg_rs::Subsampling::S444,
                (2, 1) => mozjpeg_rs::Subsampling::S422,
                (1, 2) => mozjpeg_rs::Subsampling::S440,
                _ => mozjpeg_rs::Subsampling::S420,
            };
            let config = base_config.with_subsampling(subsampling);
            let mut job = config.dyn_job();
            job.set_pulse(SharedPulse::new(StopOnly::new(c.cancellation_token())));
            if let Some(limits) = encode_limits_capped(c.current_security(), w, h) {
                job.set_limits(limits);
            }
            encode_streaming_via_row_encoder(
                job,
                src_slice,
                w,
                h,
                src_stride,
                zenpixels::PixelFormat::RGBA8_SRGB,
                zenpixels::PixelFormat::RGB8_SRGB,
                row_plan,
                c.current_security().max_threads,
                "jpg",
                &mut self.io,
                0,
            )?;
            return Ok(EncodeResult {
                w: w as i32,
                h: h as i32,
                io_id: self.io.io_id(),
                bytes: ::imageflow_types::ResultBytes::Elsewhere,
                preferred_extension: "jpg".to_owned(),
                preferred_mime_type: "image/jpeg".to_owned(),
            });
        }

        let (pixels, stride, fmt) = prepare_encoder_pixels(
            src_slice,
            w,
            h,
            src_stride,
            actual_has_alpha,
            self.matte.as_ref(),
            false,
            true,
            true,
            true,
            false,
        )?;

        // Content-adaptive chroma subsampling (matching C mozjpeg + evalchroma):
        // inspects the matted pixels directly (zero-copy) and upgrades
        // from 4:2:0 to 4:2:2 / 4:4:0 / 4:4:4 when sharp chromatic edges
        // (red/blue text, UI, graphics) would blur at 4:2:0.
        let max_s = evalchroma::PixelSize { cb: (2, 2), cr: (2, 2) };
        let eval = if fmt == zenpixels::PixelFormat::RGB8_SRGB {
            let rgb_pixels: &[rgb::RGB8] = bytemuck::cast_slice(pixels.as_ref());
            evalchroma::adjust_sampling(
                imgref::ImgRef::new_stride(rgb_pixels, w as usize, h as usize, stride / 3),
                max_s,
                f32::from(quality),
            )
        } else {
            let rgba_pixels: &[rgb::RGBA8] = bytemuck::cast_slice(pixels.as_ref());
            evalchroma::adjust_sampling(
                imgref::ImgRef::new_stride(rgba_pixels, w as usize, h as usize, stride / 4),
                max_s,
                f32::from(quality),
            )
        };
        let ch_h = eval.subsampling.cb.0.min(eval.subsampling.cr.0);
        let ch_v = eval.subsampling.cb.1.min(eval.subsampling.cr.1);
        let subsampling = match (ch_h, ch_v) {
            (1, 1) => mozjpeg_rs::Subsampling::S444,
            (2, 1) => mozjpeg_rs::Subsampling::S422,
            (1, 2) => mozjpeg_rs::Subsampling::S440,
            _ => mozjpeg_rs::Subsampling::S420,
        };
        let config = base_config.with_subsampling(subsampling);

        let mut job = config.dyn_job();
        job.set_pulse(SharedPulse::new(StopOnly::new(c.cancellation_token())));
        if let Some(limits) = encode_limits_capped(c.current_security(), w, h) {
            job.set_limits(limits);
        }
        let encoder = job.into_encoder().map_err(|e| {
            map_codec_error(ErrorKind::ImageEncodingError, "jpg encoder create", &*e)
        })?;
        let ps = zenpixels::PixelView::new(pixels.as_ref(), w, h, stride, fmt).map_err(|e| {
            FlowError::from_at_error(ErrorKind::ImageEncodingError, "pixel view", &e)
        })?;
        let output = run_pooled(c.current_security().max_threads, move || encoder.encode(ps))
            .map_err(|e| map_codec_error(ErrorKind::ImageEncodingError, "jpg encode", &*e))?;

        Self::write_output(&mut self.io, output)?;

        Ok(EncodeResult {
            w: w as i32,
            h: h as i32,
            io_id: self.io.io_id(),
            bytes: ::imageflow_types::ResultBytes::Elsewhere,
            preferred_extension: "jpg".to_owned(),
            preferred_mime_type: "image/jpeg".to_owned(),
        })
    }
}
