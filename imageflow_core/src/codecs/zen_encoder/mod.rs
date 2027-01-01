#[cfg(feature = "zen-codecs")]
mod evalchroma;
#[cfg(feature = "zen-codecs")]
mod jpeg;
mod png;
mod streaming;
#[cfg(all(test, feature = "zen-codecs"))]
mod tests;

use self::png::{
    png_benefits_from_downcast, uncompressed_png_reserve_hint, PNG_STREAMING_PIXEL_THRESHOLD,
};
use self::streaming::{
    build_encode_row_plan, check_encode_stage_memory, encode_streaming_via_row_encoder,
    opaque_matte_to_zenpixels_color, predicted_prepare_copy_bytes, prepare_encoder_pixels,
};

use super::s::{EncodeResult, EncoderPreset};
use super::Encoder;
use crate::io::IoProxy;

use crate::graphics::bitmaps::BitmapKey;
use crate::{Context, ErrorKind, FlowError, Result};
use imageflow_types::PixelFormat;
use std::io::Write;

#[cfg(feature = "zen-codecs")]
use zc::encode::Fidelity;
use zc::encode::{
    DynAnimationFrameEncoder, DynEncodeJob, DynEncoderConfig, EncodeDeclaration, EncodeOutput,
    EncodeParams,
};
use zc::how_far::StopOnly;
use zc::time::FrameDuration;
use zc::SharedPulse;
use zenpixels_convert::compact::CompactionReport;
use zenpixels_convert::{AlphaPolicy, ConvertPolicy, RowPlan};

use super::zen_decoder::{
    build_pool, check_stage_memory, encode_limits_capped, install_pooled, map_codec_error,
    run_pooled, ZenDecoder,
};

/// Encoding strategy — native JPEG path for backward compat, mozjpeg-rs with
/// content-adaptive `evalchroma` subsampling, quantized PNG via zenquant+zenpng,
/// zencodec dyn dispatch for everything else.
enum EncodeMode {
    /// Zencodec dyn dispatch (WebP, GIF, JXL, AVIF, lossless PNG, BMP)
    Zencodec(Box<dyn DynEncoderConfig>),
    /// Pure safe-Rust mozjpeg-rs encoder with content-adaptive `evalchroma`
    /// chroma subsampling (matches C `mozjpeg` + `evalchroma` on sharp UI/text).
    #[cfg(feature = "zen-codecs")]
    MozjpegRs { quality: u8, progressive: bool },
    /// Native zenjpeg streaming encoder with content-adaptive `evalchroma`
    /// chroma subsampling (and optional classic Annex K mode for `LibjpegTurbo`).
    #[cfg(feature = "zen-codecs")]
    NativeJpeg {
        quality: zenjpeg::encoder::Quality,
        evalchroma_quality: Option<f32>,
        default_subsampling: zenjpeg::encoder::ChromaSubsampling,
        classic_annex_k_quality: Option<u8>,
        auto_optimize: bool,
        optimize_huffman: Option<bool>,
        progressive: bool,
    },
    /// Lossy quantized PNG via zenquant + zenpng (replaces imagequant + lodepng)
    #[cfg(feature = "zen-codecs")]
    ZenPngQuantized {
        speed: Option<u8>,
        quality: Option<u8>,
        minimum_quality: Option<u8>,
        max_deflate: Option<bool>,
    },
}

/// Unified encoder for all zen codec formats.
///
/// Uses zencodec-types dyn dispatch for WebP, GIF, JXL, AVIF (and eventually PNG).
/// JPEG uses the native zenjpeg streaming API for exact backward compatibility.
pub struct ZenEncoder {
    mode: EncodeMode,
    pub(super) io: IoProxy,
    pub(super) matte: Option<imageflow_types::Color>,
    // Persistent frame encoder for animation
    frame_enc: Option<Box<dyn DynAnimationFrameEncoder>>,
    // Whether this format supports animation (GIF, WebP, JXL)
    supports_animation: bool,
    // Strip alpha to 24-bit RGB (e.g., EncoderPreset::Libpng { depth: Some(PngBitDepth::Png24), .. })
    force_rgb24: bool,
    // Keep 32-bit RGBA even when source is opaque (e.g., EncoderPreset::Libpng { depth: Some(PngBitDepth::Png32), .. })
    force_rgba32: bool,
    // True for uncompressed PNG (`zlib_compression == Some(0)` / `Compression::None`).
    is_uncompressed_png: bool,
    // True for PNG efforts 0..=15 where `zenpng` can stream strips when `prefer_streaming` is set.
    png_can_strip_stream: bool,
    // Format metadata
    preferred_extension: &'static str,
    preferred_mime_type: &'static str,
    // Cached max_threads-sized rayon pool, reused across animation frames + finish
    // so the codec's par_iter is bounded without re-spawning a pool per frame.
    thread_pool: Option<rayon::ThreadPool>,
    // Cancellation pulse persisted at animation-encoder setup so the final
    // finish() (in into_io, which has no Context) still honors cancellation.
    pulse: Option<SharedPulse>,
}

impl ZenEncoder {
    fn new_zencodec(
        config: Box<dyn DynEncoderConfig>,
        io: IoProxy,
        matte: Option<imageflow_types::Color>,
        supports_animation: bool,
        preferred_extension: &'static str,
        preferred_mime_type: &'static str,
    ) -> Self {
        ZenEncoder {
            mode: EncodeMode::Zencodec(config),
            io,
            matte,
            frame_enc: None,
            supports_animation,
            force_rgb24: false,
            force_rgba32: false,
            is_uncompressed_png: false,
            png_can_strip_stream: false,
            preferred_extension,
            preferred_mime_type,
            thread_pool: None,
            pulse: None,
        }
    }

    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_jpeg(
        c: &Context,
        io: IoProxy,
        quality: Option<u8>,
        progressive: Option<bool>,
        matte: Option<imageflow_types::Color>,
        generic_quality: Option<f32>,
    ) -> Result<Self> {
        if !c.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::ZenJpegEncoder) {
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "The ZenJpeg encoder has been disabled"
            ));
        }
        use zenjpeg::encoder::{ChromaSubsampling, Quality};
        // A quality_profile drives the native zenjpeg encoder in SSIMULACRA2 units
        // (Quality::ApproxSsim2, resolved through zenjpeg's ssim2->jpegli mapping);
        // explicit callers pass a libjpeg-turbo quality via `quality`.
        // Subsampling is refined per-image via `evalchroma::adjust_sampling` in
        // `write_frame` (falling back to `default_subsampling` for Gray8/unaligned).
        let (q_setting, full_chroma, evalchroma_q) = if let Some(gq) = generic_quality {
            (Quality::ApproxSsim2(gq), gq > 85.0, if gq > 85.0 { 95.0 } else { gq })
        } else {
            let q = quality.unwrap_or(75).min(100);
            (Quality::ApproxMozjpeg(q), q > 90, f32::from(q))
        };
        let default_subsampling =
            if full_chroma { ChromaSubsampling::None } else { ChromaSubsampling::Quarter };

        // JPEG doesn't support alpha — always apply matte (default white)
        let matte = Some(matte.unwrap_or(imageflow_types::Color::Srgb(
            imageflow_types::ColorSrgb::Hex("FFFFFFFF".to_owned()),
        )));

        Ok(ZenEncoder {
            mode: EncodeMode::NativeJpeg {
                quality: q_setting,
                evalchroma_quality: Some(evalchroma_q),
                default_subsampling,
                classic_annex_k_quality: None,
                auto_optimize: true,
                optimize_huffman: None,
                progressive: progressive.unwrap_or(true),
            },
            io,
            matte,
            frame_enc: None,
            supports_animation: false,
            force_rgb24: false,
            force_rgba32: false,
            is_uncompressed_png: false,
            png_can_strip_stream: false,
            preferred_extension: "jpg",
            preferred_mime_type: "image/jpeg",
            thread_pool: None,
            pulse: None,
        })
    }

    /// Zen JPEG encoder configured for libjpeg-turbo-compatible semantics.
    ///
    /// Matches legacy `MozjpegEncoder::create_classic` (`Defaults::LibJPEGv6`)
    /// and upstream `libjpeg-turbo`:
    /// - Default quality `75` when omitted.
    /// - Classic JPEG Annex K quantization tables (`QuantTablePreset::JpegAnnexK`,
    ///   clamped to baseline 8-bit values) with adaptive quantization, deringing,
    ///   and trellis disabled (`aq_enabled(false)`, `deringing(false)`,
    ///   `auto_optimize(false)`).
    /// - Content-adaptive `evalchroma` chroma subsampling (preserving sharp
    ///   chromatic edges/UI/text just like legacy `MozjpegEncoder::create_classic`).
    /// - Optional Huffman optimization — default off, matching libjpeg-turbo's
    ///   single-pass Annex K behavior. `mozjpeg-rs` always optimizes, so we route
    ///   `LibjpegTurbo` through `zenjpeg` specifically to honor the toggle.
    /// - Baseline (non-progressive) default, matching libjpeg-turbo.
    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_jpeg_libjpeg_turbo_style(
        c: &Context,
        io: IoProxy,
        quality: Option<i32>,
        progressive: Option<bool>,
        optimize_huffman_coding: Option<bool>,
        matte: Option<imageflow_types::Color>,
    ) -> Result<Self> {
        if !c.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::ZenJpegEncoder) {
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "The ZenJpeg encoder has been disabled"
            ));
        }
        use zenjpeg::encoder::{ChromaSubsampling, Quality};
        let q = quality.unwrap_or(75).clamp(0, 100) as u8;
        let default_subsampling =
            if q >= 90 { ChromaSubsampling::None } else { ChromaSubsampling::Quarter };

        let matte = Some(matte.unwrap_or(imageflow_types::Color::Srgb(
            imageflow_types::ColorSrgb::Hex("FFFFFFFF".to_owned()),
        )));

        Ok(ZenEncoder {
            mode: EncodeMode::NativeJpeg {
                quality: Quality::ApproxMozjpeg(q),
                evalchroma_quality: Some(f32::from(q)),
                default_subsampling,
                classic_annex_k_quality: Some(q.clamp(1, 100)),
                auto_optimize: false,
                optimize_huffman: Some(optimize_huffman_coding.unwrap_or(false)),
                progressive: progressive.unwrap_or(false),
            },
            io,
            matte,
            frame_enc: None,
            supports_animation: false,
            force_rgb24: false,
            force_rgba32: false,
            is_uncompressed_png: false,
            png_can_strip_stream: false,
            preferred_extension: "jpg",
            preferred_mime_type: "image/jpeg",
            thread_pool: None,
            pulse: None,
        })
    }

    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_webp(
        c: &Context,
        io: IoProxy,
        quality: Option<f32>,
        lossless: Option<bool>,
        matte: Option<imageflow_types::Color>,
        generic_quality: Option<f32>,
    ) -> Result<Self> {
        if !c.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::ZenWebPEncoder) {
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "The ZenWebP encoder has been disabled"
            ));
        }
        let lossless = lossless.unwrap_or(false);
        let config = if lossless {
            // Lossless "quality" is an effort/compression knob, not perceptual, so a
            // generic (ssim2) quality is meaningless here — keep the native value.
            zenwebp::zencodec::WebpEncoderConfig::lossless().with_quality(quality.unwrap_or(85.0))
        } else if let Some(gq) = generic_quality {
            zenwebp::zencodec::WebpEncoderConfig::lossy().with_calibrated_quality(gq)
        } else {
            zenwebp::zencodec::WebpEncoderConfig::lossy().with_quality(quality.unwrap_or(85.0))
        };

        Ok(Self::new_zencodec(
            Box::new(config),
            io,
            matte,
            // zenwebp ≥0.4.3 downgrades a 1-frame animation container to a
            // static WebP in AnimationEncoder::finalize(), so routing every
            // WebP through the animation path is safe for single-frame
            // inputs too. This lets multi-frame inputs (e.g. animated GIF →
            // WebP) preserve animation without per-call frame-count signaling.
            true,
            "webp",
            "image/webp",
        ))
    }

    #[cfg(feature = "gif")]
    pub(crate) fn create_gif(
        c: &Context,
        io: IoProxy,
        _first_frame_key: BitmapKey,
        matte: Option<imageflow_types::Color>,
    ) -> Result<Self> {
        if !c.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::ZenGifEncoder) {
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "The zengif encoder has been disabled"
            ));
        }
        let config = zengif::GifEncoderConfig::new();
        Ok(Self::new_zencodec(
            Box::new(config),
            io,
            matte,
            true, // GIF always supports animation
            "gif",
            "image/gif",
        ))
    }

    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_avif(
        c: &Context,
        io: IoProxy,
        native_quality: Option<f32>,
        generic_quality: Option<f32>,
        speed: Option<u8>,
        lossless: bool,
        matte: Option<imageflow_types::Color>,
    ) -> Result<Self> {
        if !c.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::ZenAvifEncoder) {
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "The ZenAvif encoder has been disabled"
            ));
        }
        use zc::encode::EncoderConfig as _;
        let mut config = zenavif::AvifEncoderConfig::new();
        if lossless {
            config = config.with_fidelity(Fidelity::Lossless);
        } else if let Some(q) = native_quality {
            config = config.with_quality(q.clamp(0.0, 100.0));
        } else {
            let q = generic_quality.unwrap_or(75.0).clamp(0.0, 100.0);
            config = config.with_generic_quality(q);
        }
        if let Some(s) = speed {
            config = config.with_effort_u32(u32::from(s.clamp(1, 10)));
        }

        // AVIF doesn't support alpha in lossy mode without extra work — apply matte if set
        Ok(Self::new_zencodec(
            Box::new(config),
            io,
            matte,
            false, // AVIF animation not yet supported
            "avif",
            "image/avif",
        ))
    }

    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_mozjpeg_rs(
        c: &Context,
        io: IoProxy,
        quality: Option<u8>,
        progressive: Option<bool>,
        matte: Option<imageflow_types::Color>,
    ) -> Result<Self> {
        if !c.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::MozjpegRsEncoder) {
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "The mozjpeg-rs encoder has been disabled"
            ));
        }
        let q = quality.unwrap_or(85).min(100);
        // JPEG doesn't support alpha — always apply matte (default white)
        let matte = Some(matte.unwrap_or(imageflow_types::Color::Srgb(
            imageflow_types::ColorSrgb::Hex("FFFFFFFF".to_owned()),
        )));
        Ok(ZenEncoder {
            mode: EncodeMode::MozjpegRs { quality: q, progressive: progressive.unwrap_or(true) },
            io,
            matte,
            frame_enc: None,
            supports_animation: false,
            force_rgb24: false,
            force_rgba32: false,
            is_uncompressed_png: false,
            png_can_strip_stream: false,
            preferred_extension: "jpg",
            preferred_mime_type: "image/jpeg",
            thread_pool: None,
            pulse: None,
        })
    }

    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_jxl(
        c: &Context,
        io: IoProxy,
        distance: Option<f32>,
        effort: Option<u8>,
        lossless: bool,
        generic_quality: Option<f32>,
        matte: Option<imageflow_types::Color>,
    ) -> Result<Self> {
        if !c.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::ZenJxlEncoder) {
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "The ZenJxl encoder has been disabled"
            ));
        }
        use zc::encode::EncoderConfig as _;
        let mut config = if lossless {
            zenjxl::JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless)
        } else if let Some(d) = distance {
            zenjxl::JxlEncoderConfig::new().with_distance(d.clamp(0.0, 25.0))
        } else if let Some(gq) = generic_quality {
            // quality / quality_profile → calibrated quality via zencodec Fidelity.
            zenjxl::JxlEncoderConfig::new()
                .with_fidelity(Fidelity::codec_quality(gq.clamp(0.0, 100.0)))
        } else {
            zenjxl::JxlEncoderConfig::new().with_distance(1.0)
        };
        if let Some(e) = effort {
            config = config.with_generic_effort(i32::from(e.clamp(1, 10)));
        }
        Ok(Self::new_zencodec(Box::new(config), io, matte, false, "jxl", "image/jxl"))
    }

    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_bmp(
        c: &Context,
        io: IoProxy,
        matte: Option<imageflow_types::Color>,
    ) -> Result<Self> {
        if !c.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::ZenBmpEncoder) {
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "The ZenBmp encoder has been disabled"
            ));
        }
        let config = zenbitmaps::BmpEncoderConfig::new();
        Ok(Self::new_zencodec(Box::new(config), io, matte, false, "bmp", "image/bmp"))
    }

    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_png(
        c: &Context,
        io: IoProxy,
        matte: Option<imageflow_types::Color>,
    ) -> Result<Self> {
        Self::create_png_with_deflate(c, io, None, matte)
    }

    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_png_with_deflate(
        c: &Context,
        io: IoProxy,
        max_deflate: Option<bool>,
        matte: Option<imageflow_types::Color>,
    ) -> Result<Self> {
        Self::create_png_with_options(c, io, None, None, max_deflate, matte)
    }

    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_png_with_options(
        c: &Context,
        io: IoProxy,
        depth: Option<imageflow_types::PngBitDepth>,
        zlib_compression: Option<u8>,
        max_deflate: Option<bool>,
        matte: Option<imageflow_types::Color>,
    ) -> Result<Self> {
        if !c.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::ZenPngEncoder) {
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "The ZenPng encoder has been disabled"
            ));
        }
        let compression = if let Some(level) = zlib_compression {
            match level {
                0 => zenpng::Compression::None,
                1 => zenpng::Compression::Fastest,
                2 => zenpng::Compression::Turbo,
                3..=4 => zenpng::Compression::Fast,
                5..=6 => zenpng::Compression::Balanced,
                7..=8 => zenpng::Compression::Thorough,
                _ => zenpng::Compression::High,
            }
        } else if max_deflate == Some(true) {
            zenpng::Compression::High
        } else {
            zenpng::Compression::Fast
        };
        let is_uncompressed_png = matches!(compression, zenpng::Compression::None);
        let png_can_strip_stream = matches!(
            compression,
            zenpng::Compression::None
                | zenpng::Compression::Fastest
                | zenpng::Compression::Turbo
                | zenpng::Compression::Fast
                | zenpng::Compression::Balanced
        );
        let mut config = zenpng::PngEncoderConfig::new().with_compression(compression);
        config = match c.current_security().max_threads {
            Some(1) => config.with_threading(zc::ThreadingPolicy::Sequential).with_max_threads(1),
            Some(n) => config.with_max_threads((n as usize).max(1)),
            None => config.with_max_threads(4),
        };
        let mut enc = Self::new_zencodec(Box::new(config), io, matte, false, "png", "image/png");
        enc.force_rgb24 = matches!(depth, Some(imageflow_types::PngBitDepth::Png24));
        enc.force_rgba32 = matches!(depth, Some(imageflow_types::PngBitDepth::Png32));
        enc.is_uncompressed_png = is_uncompressed_png;
        enc.png_can_strip_stream = png_can_strip_stream;
        Ok(enc)
    }

    /// Lossy quantized PNG encoder backed by Pure safe-Rust `zenquant` + `zenpng`.
    ///
    /// Mirrors `EncoderPreset::Pngquant` semantics:
    /// - `minimum_quality == None | Some(0)`: always writes an 8-bit palette PNG via `zenquant`.
    /// - `minimum_quality == Some(min_q > 0)`: checks `zenquant`'s MPE quality metric against the
    ///   calibrated quality gate and falls back to exact lossless PNG if the quantized result
    ///   does not meet `min_q`.
    #[cfg(feature = "zen-codecs")]
    pub(crate) fn create_png_quantized(
        c: &Context,
        io: IoProxy,
        speed: Option<u8>,
        quality: Option<u8>,
        minimum_quality: Option<u8>,
        max_deflate: Option<bool>,
        matte: Option<imageflow_types::Color>,
    ) -> Result<Self> {
        if !c.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::ZenPngEncoder) {
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "The ZenPng encoder has been disabled"
            ));
        }
        Ok(ZenEncoder {
            mode: EncodeMode::ZenPngQuantized { speed, quality, minimum_quality, max_deflate },
            io,
            matte,
            frame_enc: None,
            supports_animation: false,
            force_rgb24: false,
            force_rgba32: false,
            is_uncompressed_png: false,
            png_can_strip_stream: false,
            preferred_extension: "png",
            preferred_mime_type: "image/png",
            thread_pool: None,
            pulse: None,
        })
    }
}

impl ZenEncoder {
    /// Write encoded output to the IoProxy. Uses zero-copy swap for empty
    /// memory-backed output buffers; falls back to write_all otherwise.
    pub(super) fn write_output(io: &mut IoProxy, output: EncodeOutput) -> Result<()> {
        Self::write_vec(io, output.into_vec())
    }

    pub(super) fn write_vec(io: &mut IoProxy, bytes: Vec<u8>) -> Result<()> {
        if io.can_swap_output() {
            io.swap_output_vec(bytes);
            Ok(())
        } else {
            io.write_all(&bytes).map_err(|e| FlowError::from_encoder(e).at(here!()))
        }
    }
}

#[allow(clippy::infallible_destructuring_match, unreachable_patterns)]
fn zencodec_config(mode: &EncodeMode) -> &dyn DynEncoderConfig {
    match mode {
        EncodeMode::Zencodec(config) => &**config,
        _ => unreachable!("expected EncodeMode::Zencodec"),
    }
}

impl Encoder for ZenEncoder {
    fn write_frame(
        &mut self,
        c: &Context,
        _preset: &EncoderPreset,
        bitmap_key: BitmapKey,
        decoder_io_ids: &[i32],
    ) -> Result<EncodeResult> {
        return_if_cancelled!(c);

        // Determine encoding path before borrowing any mutable state.
        #[cfg(feature = "zen-codecs")]
        let native_jpeg = match &self.mode {
            EncodeMode::NativeJpeg {
                quality,
                evalchroma_quality,
                default_subsampling,
                classic_annex_k_quality,
                auto_optimize,
                optimize_huffman,
                progressive,
            } => Some((
                *quality,
                *evalchroma_quality,
                *default_subsampling,
                *classic_annex_k_quality,
                *auto_optimize,
                *optimize_huffman,
                *progressive,
            )),
            _ => None,
        };

        #[cfg(feature = "zen-codecs")]
        if let Some((
            quality,
            evalchroma_quality,
            default_subsampling,
            classic_annex_k_quality,
            auto_optimize,
            optimize_huffman,
            progressive,
        )) = native_jpeg
        {
            return self.write_native_jpeg(
                c,
                bitmap_key,
                quality,
                evalchroma_quality,
                default_subsampling,
                classic_annex_k_quality,
                auto_optimize,
                optimize_huffman,
                progressive,
            );
        }

        #[cfg(feature = "zen-codecs")]
        if let EncodeMode::ZenPngQuantized { speed, quality, minimum_quality, max_deflate } =
            self.mode
        {
            return self.write_png_quantized(
                c,
                bitmap_key,
                speed,
                quality,
                minimum_quality,
                max_deflate,
            );
        }

        #[cfg(feature = "zen-codecs")]
        if let EncodeMode::MozjpegRs { quality, progressive } = self.mode {
            return self.write_mozjpeg_rs(c, bitmap_key, quality, progressive);
        }

        // ── Zencodec path (WebP, GIF, JXL, AVIF, PNG, BMP) ──
        let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
        let bitmap = bitmaps.try_borrow(bitmap_key).map_err(|e| e.at(here!()))?;
        let src_alpha_meaningful = bitmap.alpha_meaningful();

        let (w, h) = (bitmap.w(), bitmap.h());
        let (src_slice, src_stride) = bitmap.as_strided();
        let src_view = bitmap.as_pixel_view();
        let src_view_fmt = src_view.format().clone();

        // For single-frame Zencodec, pre-scan actual opacity and grayscale via
        // zenpixels-convert CompactionReport (zero-alloc SIMD early-exit).
        let (actual_has_alpha, src_is_gray) = if !self.supports_animation {
            let stop = c.cancellation_token();
            let pulse = StopOnly::borrowed(&stop);
            let report =
                CompactionReport::measure_with_pulse(&src_view, Some(&pulse)).map_err(|e| {
                    FlowError::from_at_error(ErrorKind::ImageEncodingError, "compaction scan", &e)
                })?;
            (
                report.requires_alpha().unwrap_or(src_alpha_meaningful),
                report.requires_chroma() == Some(false),
            )
        } else {
            (src_alpha_meaningful, false)
        };

        // Enable codec strip streaming (`prefer_streaming(true)`) for uncompressed
        // PNG, tight MemBudgetPolicy, or large strip-capable PNGs (>= 1 MiPx) that
        // do NOT benefit from sub-byte grayscale (1/2/4-bit) or <=256-color palette
        // packing. Photos bail out of the palette scan in row 1 (<10 us) and keep
        // streaming (~36-48 MiB less RAM); scans and line art stay on the full-frame
        // `into_encoder()` path so `zenpng` runs sub-byte gray and PLTE packing.
        let png_wants_full_downcast = !self.supports_animation
            && self.png_can_strip_stream
            && !self.is_uncompressed_png
            && !self.force_rgb24
            && !self.force_rgba32
            && c.current_security().mem_budget_policy.is_none()
            && {
                let stop = c.cancellation_token();
                let pulse = StopOnly::borrowed(&stop);
                png_benefits_from_downcast(&src_view, actual_has_alpha, src_is_gray, Some(&pulse))?
            };
        let large_png_streaming = self.png_can_strip_stream
            && !self.is_uncompressed_png
            && u64::from(w).saturating_mul(u64::from(h)) >= PNG_STREAMING_PIXEL_THRESHOLD
            && !png_wants_full_downcast;
        let prefer_streaming = !self.supports_animation
            && (self.is_uncompressed_png
                || large_png_streaming
                || (self.png_can_strip_stream && c.current_security().mem_budget_policy.is_some()));
        let streaming_cfg = if prefer_streaming {
            zencodec_config(&self.mode)
                .dyn_with_params(&EncodeParams::new().with_prefer_streaming(true))
                .ok()
        } else {
            None
        };
        let effective_config: &dyn DynEncoderConfig =
            streaming_cfg.as_deref().unwrap_or_else(|| zencodec_config(&self.mode));
        let apply_matte_now = self.matte.is_some() && actual_has_alpha;
        let opaque_matte_info = if apply_matte_now {
            opaque_matte_to_zenpixels_color(self.matte.as_ref().unwrap())?
        } else {
            None
        };
        let opaque_matte = opaque_matte_info.map(|(c, _)| c);
        let opaque_matte_is_gray = opaque_matte_info.is_some_and(|(_, g)| g);
        let effective_alpha_meaningful = if self.force_rgb24 {
            false
        } else if let Some(m) = self.matte.as_ref() {
            if actual_has_alpha {
                !m.is_opaque()
            } else {
                false
            }
        } else {
            actual_has_alpha
        };
        let make_opaque = !effective_alpha_meaningful;
        let effective_grayscale = !self.supports_animation
            && !self.force_rgb24
            && !self.force_rgba32
            && src_is_gray
            && (!apply_matte_now || opaque_matte_is_gray);

        let supported_fmts = effective_config.supported_pixel_formats();
        let use_rgba = supported_fmts.contains(&zenpixels::PixelFormat::RGBA8_SRGB);
        let use_rgbx =
            !self.force_rgba32 && supported_fmts.contains(&zenpixels::PixelFormat::RGBX8_SRGB);
        let use_rgb8 =
            !self.force_rgba32 && supported_fmts.contains(&zenpixels::PixelFormat::RGB8_SRGB);
        let use_gray8 = !self.force_rgb24
            && !self.force_rgba32
            && supported_fmts.contains(&zenpixels::PixelFormat::GRAY8_SRGB);
        let use_graya8 = !self.force_rgb24
            && !self.force_rgba32
            && supported_fmts.contains(&zenpixels::PixelFormat::GRAYA8_SRGB);

        // Pre-flight encode memory gate: codec working-set estimate + source buffer + any private copy.
        if let Some(policy) = c.current_security().mem_budget_policy.as_ref() {
            let est_fmt = if effective_grayscale && make_opaque && use_gray8 {
                zenpixels::PixelFormat::GRAY8_SRGB
            } else if effective_grayscale && !make_opaque && use_graya8 {
                zenpixels::PixelFormat::GRAYA8_SRGB
            } else if self.force_rgb24 || (make_opaque && use_rgb8) {
                zenpixels::PixelFormat::RGB8_SRGB
            } else {
                zenpixels::PixelFormat::RGBA8_SRGB
            };
            let chars = zc::estimate::ImageCharacteristics::new(w, h, est_fmt);
            let mut env = zc::estimate::ComputeEnvironment::host();
            if let Some(n) = c.current_security().max_threads {
                env = env.with_cores(n as usize);
            }
            let est = effective_config.estimate_encode_resources(&chars, &env);
            let can_stream_rows =
                !self.supports_animation && effective_config.capabilities().push_rows();
            let copy_bytes = predicted_prepare_copy_bytes(
                w,
                h,
                actual_has_alpha,
                self.matte.as_ref(),
                self.force_rgb24,
                effective_grayscale,
                use_rgba,
                use_rgbx,
                use_rgb8,
                use_gray8,
                use_graya8,
                effective_config.capabilities().native_alpha(),
                can_stream_rows,
                prefer_streaming,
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

        // Create frame encoder on first call for animation-capable formats
        if self.supports_animation && self.frame_enc.is_none() {
            let config = zencodec_config(&self.mode);
            let mut job = config.dyn_job();
            let shared_pulse = SharedPulse::new(StopOnly::new(c.cancellation_token()));
            job.set_pulse(shared_pulse.clone());
            if let Some(limits) = encode_limits_capped(c.current_security(), w, h) {
                job.set_limits(limits);
            }

            // Try to get loop count from decoder
            for io_id in decoder_io_ids {
                if let Ok(mut codec) = c.get_codec(*io_id)
                    && let Ok(decoder) = codec.get_decoder()
                    && let Some(d) = decoder.as_any().downcast_ref::<ZenDecoder>()
                    && let Some(lc) = d.get_loop_count()
                {
                    job.set_loop_count(Some(lc));
                    break;
                }
            }

            let frame_enc = job.into_animation_frame_encoder().map_err(|e| {
                map_codec_error(
                    ErrorKind::ImageEncodingError,
                    &format!("{} frame encoder create", self.preferred_extension),
                    &*e,
                )
            })?;

            self.frame_enc = Some(frame_enc);
            // Bound this format's per-frame par_iter to max_threads — spawned once
            // and reused for every push_frame + the final finish().
            self.thread_pool = build_pool(c.current_security().max_threads);
            // Persist a cancellation pulse so finish() (into_io has no Context)
            // can still honor cancellation, mirroring the per-frame push below.
            self.pulse = Some(shared_pulse);
        }

        // Animation frame path.
        //
        // Pick the encoder's preferred 4bpp layout: RGBA if the encoder lists
        // it (every zen codec does), else BGRA with a one-pass in-place swizzle.
        //
        // Alpha handling when make_opaque is set:
        //   - native_alpha codecs (PNG/WebP/GIF/JXL/AVIF) compress whatever
        //     alpha bytes we pass into the output alpha channel. Garbage
        //     bytes = garbage output. Fill to 0xFF so the encoded alpha is
        //     valid and highly compressible.
        //   - !native_alpha codecs (JPEG) discard alpha entirely; filling is
        //     wasted work.
        if let Some(frame_enc) = self.frame_enc.as_mut() {
            let config = zencodec_config(&self.mode);
            let use_rgba =
                config.supported_pixel_formats().contains(&zenpixels::PixelFormat::RGBA8_SRGB);
            let use_rgbx = !self.force_rgba32
                && config.supported_pixel_formats().contains(&zenpixels::PixelFormat::RGBX8_SRGB);
            let use_rgb8 = !self.force_rgba32
                && config.supported_pixel_formats().contains(&zenpixels::PixelFormat::RGB8_SRGB);
            let (pixels, stride, fmt) = prepare_encoder_pixels(
                src_slice,
                w,
                h,
                src_stride,
                src_alpha_meaningful,
                self.matte.as_ref(),
                false,
                use_rgba,
                use_rgbx,
                use_rgb8,
                config.capabilities().native_alpha(),
            )?;

            let mut delay_ms = 100u32;
            for io_id in decoder_io_ids {
                if let Ok(mut codec) = c.get_codec(*io_id)
                    && let Ok(decoder) = codec.get_decoder()
                    && let Some(d) = decoder.as_any().downcast_ref::<ZenDecoder>()
                    && let Some(ms) = d.last_frame_delay_ms()
                {
                    delay_ms = ms;
                    break;
                }
            }

            let ps =
                zenpixels::PixelView::new(pixels.as_ref(), w, h, stride, fmt).map_err(|e| {
                    FlowError::from_at_error(ErrorKind::ImageEncodingError, "pixel view", &e)
                })?;

            // Thread the per-call pulse for animated frame cancellation.
            let stop = c.cancellation_token();
            install_pooled(&self.thread_pool, move || {
                let pulse = StopOnly::borrowed(&stop);
                frame_enc.push_frame(ps, FrameDuration::from_millis(delay_ms), Some(&pulse))
            })
            .map_err(|e| {
                map_codec_error(
                    ErrorKind::ImageEncodingError,
                    &format!("{} frame encode", self.preferred_extension),
                    &*e,
                )
            })?;

            return Ok(EncodeResult {
                w: w as i32,
                h: h as i32,
                io_id: self.io.io_id(),
                bytes: ::imageflow_types::ResultBytes::Elsewhere,
                preferred_extension: self.preferred_extension.to_owned(),
                preferred_mime_type: self.preferred_mime_type.to_owned(),
            });
        }

        // Single-frame encode. Never mutates shared bitmap storage.
        let needs_alpha_fill =
            make_opaque && effective_config.capabilities().native_alpha() && !self.force_rgb24;
        let wants_gray8 = effective_grayscale && make_opaque && use_gray8;
        let wants_graya8 = effective_grayscale && !make_opaque && use_graya8;
        let can_borrow_zero_copy = !wants_gray8
            && !wants_graya8
            && ((!apply_matte_now && make_opaque && use_rgbx)
                || (!apply_matte_now
                    && !self.force_rgb24
                    && use_rgba
                    && (!needs_alpha_fill
                        || zenpixels::PixelView::new(
                            src_slice,
                            w,
                            h,
                            src_stride,
                            zenpixels::PixelFormat::RGBA8_SRGB,
                        )
                        .ok()
                        .map(|v| CompactionReport::measure(&v))
                        .is_some_and(|r| r.requires_alpha() == Some(false)))));

        // Stream directly through zpc RowPlan -> DynRowEncoder whenever:
        // - `prefer_streaming` is enabled (uncompressed PNG, large strip-capable PNGs, or tight budget),
        // - a private copy or grayscale compaction would otherwise be needed,
        // and the codec supports push_rows with an opaque or absent matte.
        if !png_wants_full_downcast
            && (prefer_streaming || !can_borrow_zero_copy)
            && effective_config.capabilities().push_rows()
            && (!apply_matte_now || opaque_matte.is_some())
        {
            let (plan_dst_fmt, decl_fmt) = if wants_gray8 {
                (zenpixels::PixelFormat::GRAY8_SRGB, zenpixels::PixelFormat::GRAY8_SRGB)
            } else if wants_graya8 {
                (zenpixels::PixelFormat::GRAYA8_SRGB, zenpixels::PixelFormat::GRAYA8_SRGB)
            } else if self.force_rgb24 || (make_opaque && use_rgb8) {
                (zenpixels::PixelFormat::RGB8_SRGB, zenpixels::PixelFormat::RGB8_SRGB)
            } else if use_rgba && make_opaque {
                let opaque_rgba = zenpixels::PixelFormat::new(
                    zenpixels::SampleLayout::RGBA8,
                    zenpixels::ColorSpace::SRGB.with_alpha(zenpixels::AlphaMode::Opaque),
                )
                .map_err(|e| {
                    FlowError::from_at_error(
                        ErrorKind::ImageEncodingError,
                        "opaque rgba format",
                        &e,
                    )
                })?;
                (opaque_rgba, zenpixels::PixelFormat::RGBA8_SRGB)
            } else if use_rgba {
                (zenpixels::PixelFormat::RGBA8_SRGB, zenpixels::PixelFormat::RGBA8_SRGB)
            } else if make_opaque {
                let opaque_bgra = zenpixels::PixelFormat::new(
                    zenpixels::SampleLayout::BGRA8,
                    zenpixels::ColorSpace::SRGB.with_alpha(zenpixels::AlphaMode::Opaque),
                )
                .map_err(|e| {
                    FlowError::from_at_error(
                        ErrorKind::ImageEncodingError,
                        "opaque bgra format",
                        &e,
                    )
                })?;
                (opaque_bgra, zenpixels::PixelFormat::BGRA8_SRGB)
            } else {
                (zenpixels::PixelFormat::BGRA8_SRGB, zenpixels::PixelFormat::BGRA8_SRGB)
            };

            let plan_src_fmt =
                if !actual_has_alpha && src_view_fmt.layout() == zenpixels::SampleLayout::RGBA8 {
                    zenpixels::PixelFormat::RGBX8_SRGB
                } else {
                    src_view_fmt.clone()
                };
            let row_plan = build_encode_row_plan(
                plan_src_fmt.clone(),
                apply_matte_now,
                opaque_matte,
                plan_dst_fmt,
            )?;
            let reserve_hint = if self.is_uncompressed_png {
                uncompressed_png_reserve_hint(w, h, decl_fmt.bytes_per_pixel())
            } else {
                0
            };
            let mut job = effective_config.dyn_job();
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
                plan_src_fmt,
                decl_fmt,
                row_plan,
                c.current_security().max_threads,
                self.preferred_extension,
                &mut self.io,
                reserve_hint,
            )?;
            return Ok(EncodeResult {
                w: w as i32,
                h: h as i32,
                io_id: self.io.io_id(),
                bytes: ::imageflow_types::ResultBytes::Elsewhere,
                preferred_extension: self.preferred_extension.to_owned(),
                preferred_mime_type: self.preferred_mime_type.to_owned(),
            });
        }

        let (pixels, stride, fmt) = prepare_encoder_pixels(
            src_slice,
            w,
            h,
            src_stride,
            actual_has_alpha,
            self.matte.as_ref(),
            self.force_rgb24,
            use_rgba,
            use_rgbx,
            use_rgb8,
            effective_config.capabilities().native_alpha(),
        )?;

        let mut job = effective_config.dyn_job();
        job.set_pulse(SharedPulse::new(StopOnly::new(c.cancellation_token())));
        if let Some(limits) = encode_limits_capped(c.current_security(), w, h) {
            job.set_limits(limits);
        }
        let encoder = job.into_encoder().map_err(|e| {
            map_codec_error(
                ErrorKind::ImageEncodingError,
                &format!("{} encoder create", self.preferred_extension),
                &*e,
            )
        })?;

        let ps = zenpixels::PixelView::new(pixels.as_ref(), w, h, stride, fmt).map_err(|e| {
            FlowError::from_at_error(ErrorKind::ImageEncodingError, "pixel view", &e)
        })?;
        // Bound the encoder's rayon parallelism to the job's max_threads.
        let output = run_pooled(c.current_security().max_threads, move || encoder.encode(ps))
            .map_err(|e| {
                map_codec_error(
                    ErrorKind::ImageEncodingError,
                    &format!("{} encode", self.preferred_extension),
                    &*e,
                )
            })?;

        Self::write_output(&mut self.io, output)?;

        Ok(EncodeResult {
            w: w as i32,
            h: h as i32,
            io_id: self.io.io_id(),
            bytes: ::imageflow_types::ResultBytes::Elsewhere,
            preferred_extension: self.preferred_extension.to_owned(),
            preferred_mime_type: self.preferred_mime_type.to_owned(),
        })
    }

    fn into_io(self: Box<Self>) -> Result<IoProxy> {
        if let Some(frame_enc) = self.frame_enc {
            // Persisted at setup (into_io has no Context); honored by codecs that
            // check the per-call pulse during the final flush/encode.
            let pulse = self.pulse.clone();
            let output = install_pooled(&self.thread_pool, move || {
                frame_enc.finish(pulse.as_ref().map(|p| p as &dyn zc::Pulse))
            })
            .map_err(|e| {
                map_codec_error(
                    ErrorKind::ImageEncodingError,
                    &format!("{} finish", self.preferred_extension),
                    &*e,
                )
            })?;
            let mut io = self.io;
            Self::write_output(&mut io, output)?;
            Ok(io)
        } else {
            Ok(self.io)
        }
    }

    fn supports_animation(&self) -> bool {
        self.supports_animation
    }
}
