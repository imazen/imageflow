#[cfg(feature = "zen-codecs")]
use super::streaming::{
    check_encode_stage_memory, predicted_prepare_copy_bytes, prepare_encoder_pixels,
};
#[cfg(feature = "zen-codecs")]
use super::ZenEncoder;
#[cfg(feature = "zen-codecs")]
use crate::codecs::s::EncodeResult;
#[cfg(feature = "zen-codecs")]
use crate::codecs::zen_decoder::run_pooled;
#[cfg(feature = "zen-codecs")]
use crate::graphics::bitmaps::BitmapKey;
#[cfg(feature = "zen-codecs")]
use crate::{Context, ErrorKind, FlowError, Result};
#[cfg(feature = "zen-codecs")]
use std::io::Write;
#[cfg(feature = "zen-codecs")]
use zc::how_far::StopOnly;

/// Pixel-count threshold (1 MiPx = 1024×1024) above which `zenpng` enables
/// `prefer_streaming(true)` (`DowncastFlags::none()`) for strip-capable efforts (0..=15)
/// so `PngRowEncoder` streams in ~512 KiB strips instead of buffering the full frame,
/// while imageflow pre-scans opacity, grayscale, and sub-byte/palette eligibility.
pub(super) const PNG_STREAMING_PIXEL_THRESHOLD: u64 = 1_048_576;

/// Fast, zero-heap early-exit check for whether a large PNG (`>= 1 MiPx`) can
/// benefit from `zenpng`'s sub-byte grayscale (1/2/4-bit) or indexed palette
/// (`<= 256` unique colors) downcasting.
///
/// Photographic images hit >256 unique colors (or a non-sub-byte gray value) in
/// the first row and exit in microseconds, keeping low-RAM strip streaming active.
/// B&W scans, line art, and `<= 256`-color graphics return `true` so `zenpng`
/// runs full lossless packing instead of emitting uncompressed 8-bit grayscale/RGB.
pub(super) fn png_benefits_from_downcast(
    view: &zenpixels::PixelView<'_>,
    actual_has_alpha: bool,
    is_gray: bool,
    pulse: Option<&dyn zc::Pulse>,
) -> Result<bool> {
    let w = view.width() as usize;
    let h = view.height() as usize;
    let bpp = view.format().bytes_per_pixel();
    if bpp != 4 {
        return Ok(false);
    }

    // For opaque grayscale images, streaming already emits 8-bit Gray8 (1 B/px).
    // Downcasting only saves space when every gray value fits sub-byte gray
    // (`v % 17 == 0`: 1-bit {0,255}, 2-bit {0,85,170,255}, 4-bit {0,17,...,255})
    // or has <= 16 distinct shades (4-bit palette).
    if is_gray && !actual_has_alpha {
        let mut all_mul_17 = true;
        let mut seen = [0u64; 4]; // 256-bit set for all u8 values
        let mut unique = 0u32;
        for y in 0..h {
            if y & 63 == 0
                && let Some(p) = pulse
                && let Err(reason) = p.check()
            {
                return Err(FlowError::from(reason).at(here!()));
            }
            let row = &view.row(y as u32)[..w * 4];
            for px in row.as_chunks::<4>().0 {
                let g = px[0];
                if all_mul_17 && g % 17 != 0 {
                    all_mul_17 = false;
                }
                let word = (g >> 6) as usize;
                let bit = 1u64 << (g & 63);
                if (seen[word] & bit) == 0 {
                    seen[word] |= bit;
                    unique += 1;
                }
                if !all_mul_17 && unique > 16 {
                    return Ok(false);
                }
            }
        }
        return Ok(all_mul_17 || unique <= 16);
    }

    // For color or alpha images, check whether <= 256 unique colors exist using
    // a zero-heap 512-slot open-addressed table on the stack (4 KiB).
    // Key encoding: (packed_rgba_or_rgb | (1 << 32)) so 0 marks empty slots.
    const TABLE_SIZE: usize = 512;
    const TABLE_MASK: usize = TABLE_SIZE - 1;
    let mut table = [0u64; TABLE_SIZE];
    let mut unique = 0u32;
    for y in 0..h {
        if y & 63 == 0
            && let Some(p) = pulse
            && let Err(reason) = p.check()
        {
            return Err(FlowError::from(reason).at(here!()));
        }
        let row = &view.row(y as u32)[..w * 4];
        for px in row.as_chunks::<4>().0 {
            let a = if actual_has_alpha { px[3] } else { 255 };
            let raw = u32::from_le_bytes([px[0], px[1], px[2], a]);
            let key = u64::from(raw) | (1u64 << 32);
            let mut idx = (raw.wrapping_mul(0x9E37_79B1) as usize >> 23) & TABLE_MASK;
            loop {
                let slot = table[idx];
                if slot == key {
                    break;
                }
                if slot == 0 {
                    unique += 1;
                    if unique > 256 {
                        return Ok(false);
                    }
                    table[idx] = key;
                    break;
                }
                idx = (idx + 1) & TABLE_MASK;
            }
        }
    }
    Ok(true)
}

/// Exact output-size reservation hint for uncompressed PNG (`zlib_compression == 0`)
/// when collecting into an in-memory `Vec<u8>`, avoiding repeated `Vec` doubling reallocs.
#[inline]
pub(super) fn uncompressed_png_reserve_hint(w: u32, h: u32, dst_bpp: usize) -> usize {
    let row_bytes = (w as usize).saturating_mul(dst_bpp).saturating_add(1);
    let total_filtered = row_bytes.saturating_mul(h as usize);
    let num_blocks = total_filtered.div_ceil(65535).max(1);
    total_filtered.saturating_add(num_blocks.saturating_mul(5)).saturating_add(1024)
}

/// Calibrated quality (0–100) → MPE threshold matching `zenpng`'s internal calibration.
#[cfg(feature = "zen-codecs")]
fn png_quality_to_mpe(quality: f32) -> f32 {
    const TABLE: [(f32, f32); 14] = [
        (100.0, 0.000),
        (99.0, 0.003),
        (95.0, 0.007),
        (90.0, 0.011),
        (85.0, 0.015),
        (80.0, 0.020),
        (75.0, 0.026),
        (70.0, 0.031),
        (60.0, 0.037),
        (50.0, 0.044),
        (40.0, 0.052),
        (30.0, 0.060),
        (10.0, 0.085),
        (0.0, 0.100),
    ];
    let q = quality.clamp(0.0, 100.0);
    if q >= TABLE[0].0 {
        return TABLE[0].1;
    }
    for pair in TABLE.windows(2) {
        let (q_hi, m_hi) = pair[0];
        let (q_lo, m_lo) = pair[1];
        if q >= q_lo {
            let t = (q_hi - q) / (q_hi - q_lo);
            return m_hi + t * (m_lo - m_hi);
        }
    }
    TABLE[TABLE.len() - 1].1
}

#[cfg(feature = "zen-codecs")]
impl ZenEncoder {
    pub(super) fn write_png_quantized(
        &mut self,
        c: &Context,
        bitmap_key: BitmapKey,
        speed: Option<u8>,
        quality: Option<u8>,
        minimum_quality: Option<u8>,
        max_deflate: Option<bool>,
    ) -> Result<EncodeResult> {
        let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
        let bitmap = bitmaps.try_borrow(bitmap_key).map_err(|e| e.at(here!()))?;
        let src_alpha_meaningful = bitmap.alpha_meaningful();
        let (w, h) = (bitmap.w(), bitmap.h());
        let (src_slice, src_stride) = bitmap.as_strided();

        if let Some(policy) = c.current_security().mem_budget_policy.as_ref() {
            let est = zc::estimate::ResourceEstimate::unknown();
            let copy_bytes = predicted_prepare_copy_bytes(
                w,
                h,
                src_alpha_meaningful,
                self.matte.as_ref(),
                false,
                false,
                true,
                false,
                false,
                false,
                false,
                true,
                false,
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

        let (rgba_bytes, rgba_stride, rgba_fmt) = prepare_encoder_pixels(
            src_slice,
            w,
            h,
            src_stride,
            src_alpha_meaningful,
            self.matte.as_ref(),
            false,
            true,
            false,
            false,
            true,
        )?;

        let zq_quality = match speed {
            Some(1..=2) => zenpng::QuantizeQuality::Best,
            Some(7..=10) => zenpng::QuantizeQuality::Fast,
            _ => zenpng::QuantizeQuality::Balanced,
        };
        let target_q = quality.unwrap_or(100).min(100);
        let min_q = minimum_quality.unwrap_or(0).min(target_q);

        let quantizer = zenpng::ZenquantQuantizer::new()
            .with_quality(zq_quality)
            .with_compute_quality_metric(min_q > 0);

        let mut encode_config =
            zenpng::PngEncoderConfig::new().with_compression(if max_deflate == Some(true) {
                zenpng::Compression::High
            } else {
                zenpng::Compression::Balanced
            });
        encode_config = match c.current_security().max_threads {
            Some(1) => {
                encode_config.with_threading(zc::ThreadingPolicy::Sequential).with_max_threads(1)
            }
            Some(n) => encode_config.with_max_threads((n as usize).max(1)),
            None => encode_config.with_max_threads(4),
        };

        let stop = c.cancellation_token();
        let view = zenpixels::PixelView::new(rgba_bytes.as_ref(), w, h, rgba_stride, rgba_fmt)
            .map_err(|e| {
                FlowError::from_at_error(ErrorKind::ImageEncodingError, "pixel view", &e)
            })?;
        let png_bytes = run_pooled(c.current_security().max_threads, move || {
            let pulse = StopOnly::borrowed(&stop);
            let req = zenpng::EncodeRequest::new(&encode_config).with_pulse(&pulse);
            if min_q > 0 {
                let gate = zenpng::QualityGate::MaxMpe(png_quality_to_mpe(f32::from(min_q)));
                req.encode_auto(view, &quantizer, gate).map(zenpng::EncodedPng::into_vec)
            } else {
                req.encode_quantized(view, &quantizer).map(zenpng::EncodedPng::into_vec)
            }
        })
        .map_err(|e| {
            let kind = match e.error() {
                zenpng::PngError::Stopped(enough::StopReason::TimedOut) => {
                    ErrorKind::OperationTimedOut
                }
                zenpng::PngError::Stopped(_) => ErrorKind::OperationCancelled,
                _ => ErrorKind::ImageEncodingError,
            };
            FlowError::from_at_error(kind, "zenpng quantized encode", &e)
        })?;

        if self.io.can_swap_output() {
            self.io.swap_output_vec(png_bytes);
        } else {
            self.io.write_all(&png_bytes).map_err(|e| FlowError::from_encoder(e).at(here!()))?;
        }

        Ok(EncodeResult {
            w: w as i32,
            h: h as i32,
            io_id: self.io.io_id(),
            bytes: ::imageflow_types::ResultBytes::Elsewhere,
            preferred_extension: "png".to_owned(),
            preferred_mime_type: "image/png".to_owned(),
        })
    }
}
