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
};
use zc::how_far::StopOnly;
use zc::time::FrameDuration;
use zc::SharedPulse;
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
    io: IoProxy,
    matte: Option<imageflow_types::Color>,
    // Persistent frame encoder for animation
    frame_enc: Option<Box<dyn DynAnimationFrameEncoder>>,
    // Whether this format supports animation (GIF, WebP, JXL)
    supports_animation: bool,
    // Strip alpha to 24-bit RGB (e.g., EncoderPreset::Libpng { depth: Some(PngBitDepth::Png24), .. })
    force_rgb24: bool,
    // Keep 32-bit RGBA even when source is opaque (e.g., EncoderPreset::Libpng { depth: Some(PngBitDepth::Png32), .. })
    force_rgba32: bool,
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
        quality: Option<f32>,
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
        let mut config = zenavif::AvifEncoderConfig::new();
        if lossless {
            config = config.with_lossless(true);
        } else {
            let q = quality.unwrap_or(75.0).clamp(0.0, 100.0);
            config = config.with_generic_quality(q);
        }
        if let Some(s) = speed {
            config = config.with_effort_u32(s as u32);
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
        let config = if lossless {
            zenjxl::JxlEncoderConfig::new().with_fidelity(Fidelity::Lossless)
        } else if let Some(gq) = generic_quality {
            // quality_profile → calibrated quality via zencodec Fidelity.
            zenjxl::JxlEncoderConfig::new().with_fidelity(Fidelity::codec_quality(gq))
        } else {
            let d = distance.unwrap_or(1.0).clamp(0.0, 25.0);
            zenjxl::JxlEncoderConfig::new().with_distance(d)
        };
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
        let mut config = zenpng::PngEncoderConfig::new();
        if let Some(level) = zlib_compression {
            let compression = match level {
                0 => zenpng::Compression::None,
                1 => zenpng::Compression::Fastest,
                2 => zenpng::Compression::Turbo,
                3..=4 => zenpng::Compression::Fast,
                5..=6 => zenpng::Compression::Balanced,
                7..=8 => zenpng::Compression::Thorough,
                _ => zenpng::Compression::High,
            };
            config = config.with_compression(compression);
        } else if max_deflate == Some(true) {
            config = config.with_compression(zenpng::Compression::High);
        } else {
            config = config.with_compression(zenpng::Compression::Fast);
        }
        config = match c.current_security().max_threads {
            Some(1) => config.with_threading(zc::ThreadingPolicy::Sequential).with_max_threads(1),
            Some(n) => config.with_max_threads((n as usize).max(1)),
            None => config.with_max_threads(4),
        };
        let mut enc = Self::new_zencodec(Box::new(config), io, matte, false, "png", "image/png");
        enc.force_rgb24 = matches!(depth, Some(imageflow_types::PngBitDepth::Png24));
        enc.force_rgba32 = matches!(depth, Some(imageflow_types::PngBitDepth::Png32));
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
    fn write_output(io: &mut IoProxy, output: EncodeOutput) -> Result<()> {
        Self::write_vec(io, output.into_vec())
    }

    fn write_vec(io: &mut IoProxy, bytes: Vec<u8>) -> Result<()> {
        if io.can_swap_output() {
            io.swap_output_vec(bytes);
            Ok(())
        } else {
            io.write_all(&bytes).map_err(|e| FlowError::from_encoder(e).at(here!()))
        }
    }
}

/// Default strip height for streaming `RowPlan` matte compositing / row-push encoding.
/// At 4000 px wide × 3 bpp, 32 rows is ~384 KiB (vs 48 MiB for a 12 MP 4bpp copy).
const ENCODE_STREAM_STRIP_ROWS: usize = 32;

/// Exact IEC 61966-2-1 sRGB u8 → linear f32 transfer for matte colors.
#[inline]
fn srgb_u8_to_linear(v: u8) -> f32 {
    let s = f32::from(v) / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// Convert an opaque `imageflow_types::Color` matte to a linear-light `zenpixels::Color`.
/// Returns `Ok(None)` for semi-transparent mattes (`alpha < 255`), which retain output alpha
/// and use `blend::apply_matte_rgba_bytes` instead.
fn opaque_matte_to_zenpixels_color(
    matte: &imageflow_types::Color,
) -> Result<Option<zenpixels::Color>> {
    let rgba = matte.to_color_32().map_err(|e| FlowError::from(e).at(here!()))?.to_rgba8();
    if rgba.a < 255 {
        return Ok(None);
    }
    Ok(Some(zenpixels::Color::linear(
        [srgb_u8_to_linear(rgba.r), srgb_u8_to_linear(rgba.g), srgb_u8_to_linear(rgba.b)],
        zenpixels::Primaries::Bt709,
    )))
}

/// Build a `zenpixels_convert::RowPlan` for streaming encoder pixel adaptation / linear-light
/// opaque matte compositing from our internal 4bpp `RGBA8`/`RGBX8` bitmap rows.
fn build_encode_row_plan(
    src_alpha_meaningful: bool,
    opaque_matte: Option<zenpixels::Color>,
    dst_fmt: zenpixels::PixelFormat,
) -> Result<RowPlan> {
    let src_fmt = if src_alpha_meaningful {
        zenpixels::PixelFormat::RGBA8_SRGB
    } else {
        zenpixels::PixelFormat::RGBX8_SRGB
    };
    let alpha_policy = if let Some(c) = opaque_matte
        && src_alpha_meaningful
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
/// avoiding any full-frame intermediate pixel buffer in imageflow.
#[allow(clippy::too_many_arguments)]
fn encode_streaming_via_row_encoder(
    job: Box<dyn DynEncodeJob>,
    src: &[u8],
    w: u32,
    h: u32,
    src_stride: usize,
    decl_fmt: zenpixels::PixelFormat,
    row_plan: RowPlan,
    max_threads: Option<u32>,
    ext: &str,
) -> Result<Vec<u8>> {
    let decl = EncodeDeclaration::new(w, h, decl_fmt.clone());
    let mut row_enc = job.into_row_encoder(&decl).map_err(|e| {
        map_codec_error(ErrorKind::ImageEncodingError, &format!("{ext} row encoder create"), &*e)
    })?;
    let w_usize = w as usize;
    let h_usize = h as usize;
    let src_row_bytes = w_usize.checked_mul(4).ok_or_else(|| err_oom!())?;
    let dst_bpp = decl_fmt.bytes_per_pixel();
    let dst_stride = w_usize.checked_mul(dst_bpp).ok_or_else(|| err_oom!())?;
    let strip_rows = match row_enc.preferred_strip_height() {
        0 | 1 => ENCODE_STREAM_STRIP_ROWS,
        s => (s as usize).clamp(16, 64),
    }
    .min(h_usize)
    .max(1);
    let strip_cap = strip_rows.checked_mul(dst_stride).ok_or_else(|| err_oom!())?;
    let mut strip_buf = Vec::new();
    strip_buf.try_reserve_exact(strip_cap).map_err(|_| err_oom!())?;
    strip_buf.resize(strip_cap, 0);

    run_pooled(max_threads, move || {
        let mut out = Vec::new();
        for y0 in (0..h_usize).step_by(strip_rows) {
            let chunk_h = (h_usize - y0).min(strip_rows);
            for dy in 0..chunk_h {
                let s = (y0 + dy) * src_stride;
                let d = dy * dst_stride;
                row_plan
                    .convert_row(&src[s..s + src_row_bytes], &mut strip_buf[d..d + dst_stride], w)
                    .map_err(|e| {
                        FlowError::from_at_error(ErrorKind::ImageEncodingError, "row convert", &e)
                    })?;
            }
            let view = zenpixels::PixelView::new(
                &strip_buf[..chunk_h * dst_stride],
                w,
                chunk_h as u32,
                dst_stride,
                decl_fmt.clone(),
            )
            .map_err(|e| {
                FlowError::from_at_error(ErrorKind::ImageEncodingError, "pixel view", &e)
            })?;
            row_enc.push_rows(view).map_err(|e| {
                map_codec_error(ErrorKind::ImageEncodingError, &format!("{ext} row encode"), &*e)
            })?;
            row_enc.take_output(&mut out);
        }
        let final_out = row_enc.finish().map_err(|e| {
            map_codec_error(ErrorKind::ImageEncodingError, &format!("{ext} row finish"), &*e)
        })?;
        if out.is_empty() {
            Ok(final_out.into_vec())
        } else {
            out.extend_from_slice(final_out.data());
            Ok(out)
        }
    })
}

/// Evaluate `evalchroma::adjust_sampling` over matted `RGB8` pixels using a 3-row
/// sliding `RowPlan` ring buffer (`3 * w * 3` bytes) instead of materializing a full
/// matted frame. Matches `evalchroma::adjust_sampling` (Apache-2.0 OR MIT) bit-for-bit.
#[cfg(feature = "zen-codecs")]
fn evalchroma_matted_subsampling(
    src: &[u8],
    w: usize,
    h: usize,
    src_stride: usize,
    row_plan: &RowPlan,
    mut subsampling: evalchroma::PixelSize,
    chroma_quality: f32,
) -> Result<evalchroma::PixelSize> {
    #[inline]
    fn rgb_to_cbcr_q(px: &[u8]) -> (u16, u16, u16) {
        let r = i16::from(px[0]);
        let g = i16::from(px[1]);
        let b = i16::from(px[2]);
        let y = (3 * r + 5 * g + b) as u16;
        let cb = 3 * b - 2 * g - r;
        let cr = 6 * r - 5 * g - b;
        if cr >= 0 {
            (y, (cb + 3 * 255) as u16, (cr + 6 * 255) as u16)
        } else {
            (y, (cb / 2 + 3 * 255) as u16, (cr / 2 + 6 * 255) as u16)
        }
    }

    #[inline]
    fn gradient_diff(c0: (u16, u16, u16), r1: &[u8], c2: (u16, u16, u16)) -> (u32, u32) {
        let c1 = rgb_to_cbcr_q(r1);
        let cb_d = i32::from(c0.1 + c2.1) - 2 * i32::from(c1.1);
        let cr_d = i32::from(c0.2 + c2.2) - 2 * i32::from(c1.2);
        let y_max = 9 * 255;
        let contrast_boost = i32::from(y_max - (y_max / 2 - c1.0 as i16).abs());
        let edge = i32::from((c0.0 as i16 - c2.0 as i16).abs());
        let no_edge_boost = i32::from(y_max) * 2 - edge;
        let boost = (no_edge_boost + contrast_boost) as u32 / 32;
        let cb_diff = cb_d.pow(2) as u32 * boost / 128;
        let cr_diff = cr_d.pow(2) as u32 * boost / 128;
        (cb_diff, cr_diff)
    }

    #[inline]
    fn adjust_ch(
        w: usize,
        h: usize,
        mut sampling: (u8, u8),
        threshold: u32,
        mut horiz: u32,
        mut vert: u32,
    ) -> (u8, u8) {
        if horiz == 0 {
            sampling.0 = 2;
        }
        if vert == 0 {
            sampling.1 = 2;
        }
        match w {
            0..=100 => horiz *= 2,
            101..=1920 => {}
            _ => horiz /= 2,
        }
        match h {
            0..=100 => vert *= 2,
            101..=1600 => {}
            _ => vert /= 2,
        }
        if horiz > 40 * threshold {
            sampling.0 = 1;
        }
        if vert > 32 * threshold {
            sampling.1 = 1;
        }
        if sampling == (2, 2) && vert + horiz > 64 * threshold {
            sampling = (2, 1);
        }
        sampling
    }

    if w <= 8 {
        subsampling.cb.0 = 1;
        subsampling.cr.0 = 1;
    }
    if h <= 8 {
        subsampling.cb.1 = 1;
        subsampling.cr.1 = 1;
    }
    if !(subsampling.cb.0 >= 2
        || subsampling.cb.1 >= 2
        || subsampling.cr.0 >= 2
        || subsampling.cr.1 >= 2)
    {
        return Ok(subsampling);
    }

    let threshold = (130.0 - chroma_quality * 1.21).powf(1.56) as u32;
    if h < 3 || w < 3 {
        return Ok(evalchroma::PixelSize {
            cb: adjust_ch(w, h, subsampling.cb, threshold * 9 / 8, 0, 0),
            cr: adjust_ch(w, h, subsampling.cr, threshold, 0, 0),
        });
    }

    let break_if_exceeds = 60 * threshold;
    let src_row_bytes = w.checked_mul(4).ok_or_else(|| err_oom!())?;
    let rgb_row_bytes = w.checked_mul(3).ok_or_else(|| err_oom!())?;
    let mut ring = Vec::new();
    let ring_bytes = rgb_row_bytes.checked_mul(3).ok_or_else(|| err_oom!())?;
    ring.try_reserve_exact(ring_bytes).map_err(|_| err_oom!())?;
    ring.resize(ring_bytes, 0);

    let convert = |y: usize, dst: &mut [u8]| -> Result<()> {
        let s = y * src_stride;
        row_plan.convert_row(&src[s..s + src_row_bytes], dst, w as u32).map_err(|e| {
            FlowError::from_at_error(ErrorKind::ImageEncodingError, "evalchroma row convert", &e)
        })
    };

    let (r0_slice, rest) = ring.split_at_mut(rgb_row_bytes);
    let (r1_slice, r2_slice) = rest.split_at_mut(rgb_row_bytes);
    convert(0, r0_slice)?;
    convert(1, r1_slice)?;
    convert(2, r2_slice)?;

    let mut sumh = (0usize, 0usize);
    let mut sumv = (0usize, 0usize);
    let mut max_sumv = (0u32, 0u32);
    let mut max_sumh = (0u32, 0u32);
    let mut fragment_height = 0usize;
    let fragment_max_height = if h > 128 { h.div_ceil(6) } else { h.div_ceil(4).max(16) };

    let mut next_y = 3usize;
    // Rotate indices into the 3-row ring without copying row2 -> row0.
    let (mut i0, mut i1, mut i2) = (0usize, 1usize, 2usize);
    loop {
        let row0 = &ring[i0 * rgb_row_bytes..(i0 + 1) * rgb_row_bytes];
        let row1 = &ring[i1 * rgb_row_bytes..(i1 + 1) * rgb_row_bytes];
        let row2 = &ring[i2 * rgb_row_bytes..(i2 + 1) * rgb_row_bytes];

        let mut c0 = rgb_to_cbcr_q(&row0[0..3]);
        for pair in 0..(w - 2) / 2 {
            let x = pair * 2;
            let a0 = c0;
            let b0 = &row0[(x + 1) * 3..(x + 2) * 3];
            c0 = rgb_to_cbcr_q(&row0[(x + 2) * 3..(x + 3) * 3]);
            let a1 = &row1[x * 3..(x + 1) * 3];
            let a2 = rgb_to_cbcr_q(&row2[x * 3..(x + 1) * 3]);

            let gh = gradient_diff(a0, b0, c0);
            let gv = gradient_diff(a0, a1, a2);
            sumh.0 += gh.0 as usize;
            sumh.1 += gh.1 as usize;
            sumv.0 += gv.0 as usize;
            sumv.1 += gv.1 as usize;
        }

        fragment_height += 1;
        if fragment_height >= fragment_max_height {
            max_sumh.0 = max_sumh.0.max((sumh.0 / (fragment_height * w)) as u32);
            max_sumh.1 = max_sumh.1.max((sumh.1 / (fragment_height * w)) as u32);
            max_sumv.0 = max_sumv.0.max((sumv.0 / (fragment_height * w)) as u32);
            max_sumv.1 = max_sumv.1.max((sumv.1 / (fragment_height * w)) as u32);
            if (max_sumv.0 > break_if_exceeds || max_sumh.0 > break_if_exceeds)
                && (max_sumv.1 > break_if_exceeds || max_sumh.1 > break_if_exceeds)
            {
                break;
            }
            sumh = (0, 0);
            sumv = (0, 0);
            fragment_height = 0;
        }

        if next_y + 1 >= h {
            break;
        }
        // Old row2 becomes new row0; old row0/row1 slots receive next_y and next_y + 1.
        let new_i0 = i2;
        let new_i1 = i0;
        let new_i2 = i1;
        convert(next_y, &mut ring[new_i1 * rgb_row_bytes..(new_i1 + 1) * rgb_row_bytes])?;
        convert(next_y + 1, &mut ring[new_i2 * rgb_row_bytes..(new_i2 + 1) * rgb_row_bytes])?;
        i0 = new_i0;
        i1 = new_i1;
        i2 = new_i2;
        next_y += 2;
    }

    if fragment_height > 16 {
        max_sumh.0 = max_sumh.0.max((sumh.0 / (fragment_height * w)) as u32);
        max_sumh.1 = max_sumh.1.max((sumh.1 / (fragment_height * w)) as u32);
        max_sumv.0 = max_sumv.0.max((sumv.0 / (fragment_height * w)) as u32);
        max_sumv.1 = max_sumv.1.max((sumv.1 / (fragment_height * w)) as u32);
    }

    Ok(evalchroma::PixelSize {
        cb: adjust_ch(w, h, subsampling.cb, threshold * 9 / 8, max_sumh.0, max_sumv.0),
        cr: adjust_ch(w, h, subsampling.cr, threshold, max_sumh.1, max_sumv.1),
    })
}

#[allow(clippy::infallible_destructuring_match, unreachable_patterns)]
fn zencodec_config(mode: &EncodeMode) -> &dyn DynEncoderConfig {
    match mode {
        EncodeMode::Zencodec(config) => &**config,
        _ => unreachable!("expected EncodeMode::Zencodec"),
    }
}

/// Copy packed rows from a strided 4bpp RGBA/RGBX slice into a private buffer
/// using fallible reservation so allocation failure reports OOM cleanly.
fn copy_packed_4bpp(src: &[u8], w: usize, h: usize, src_stride: usize) -> Result<Vec<u8>> {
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
fn check_encode_stage_memory(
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

/// True when every pixel's alpha byte in a strided 4bpp BGRA/RGBA buffer is
/// already `0xFF`, allowing zero-copy borrowing without allocating a private
/// copy to normalize unused alpha.
fn all_alpha_opaque_strided(src: &[u8], w: usize, h: usize, src_stride: usize) -> bool {
    let row_bytes = w * 4;
    for y in 0..h {
        let row = &src[y * src_stride..y * src_stride + row_bytes];
        if row.as_chunks::<4>().0.iter().any(|px| px[3] != 0xFF) {
            return false;
        }
    }
    true
}

/// Predict the private copy bytes `prepare_encoder_pixels` / streaming row
/// encode will allocate so the encode memory-budget gate can reject before
/// allocating.
#[allow(clippy::too_many_arguments)]
fn predicted_prepare_copy_bytes(
    w: u32,
    h: u32,
    src_alpha_meaningful: bool,
    matte: Option<&imageflow_types::Color>,
    force_rgb24: bool,
    use_rgba: bool,
    use_rgbx: bool,
    use_rgb8: bool,
    native_alpha: bool,
    can_stream_rows: bool,
) -> u64 {
    let px = (w as u64).saturating_mul(h as u64);
    let apply_matte_now = matte.is_some() && src_alpha_meaningful;
    let matte_is_opaque = matte.is_some_and(|m| m.is_opaque());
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
        return 0;
    }
    if !apply_matte_now && !force_rgb24 && use_rgba && !needs_alpha_fill {
        return 0;
    }

    let wants_rgb8 = force_rgb24 || (make_opaque && use_rgb8);
    let dst_bpp: u64 = if wants_rgb8 { 3 } else { 4 };
    if can_stream_rows && (!apply_matte_now || matte_is_opaque) {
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
fn prepare_encoder_pixels<'a>(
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
    let opaque_matte =
        if apply_matte_now { opaque_matte_to_zenpixels_color(matte.unwrap())? } else { None };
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
        && (!needs_alpha_fill || all_alpha_opaque_strided(src, w as usize, h as usize, src_stride))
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

        let row_plan = build_encode_row_plan(src_alpha_meaningful, opaque_matte, plan_dst_fmt)?;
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
        crate::graphics::blend::apply_matte_rgba_bytes(&mut owned, matte.unwrap().clone())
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
            // ── Native JPEG path ──
            let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
            let bitmap = bitmaps.try_borrow(bitmap_key).map_err(|e| e.at(here!()))?;
            let src_alpha_meaningful = bitmap.alpha_meaningful();

            let w = bitmap.w() as usize;
            let h = bitmap.h() as usize;
            let (src_slice, src_stride) = bitmap.as_strided();
            let src_fmt = bitmap.pixel_format().map_err(|e| e.at(here!()))?;

            let needs_matte_copy = src_alpha_meaningful && src_fmt == PixelFormat::Bgra32;
            let default_white = imageflow_types::Color::Srgb(imageflow_types::ColorSrgb::Hex(
                "FFFFFFFF".to_owned(),
            ));
            let matte_color = self.matte.as_ref().unwrap_or(&default_white);
            let stream_matte_plan = if needs_matte_copy {
                if let Some(zpc_color) = opaque_matte_to_zenpixels_color(matte_color)? {
                    Some(build_encode_row_plan(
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
            let private_matted: Option<Vec<u8>> = if needs_matte_copy && stream_matte_plan.is_none()
            {
                let mut owned = copy_packed_4bpp(src_slice, w, h, src_stride)?;
                crate::graphics::blend::apply_matte_rgba_bytes(&mut owned, matte_color.clone())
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
                            if eval_stride.is_multiple_of(4)
                                && eval_pixels.len().is_multiple_of(4) =>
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
                            if eval_stride.is_multiple_of(3)
                                && eval_pixels.len().is_multiple_of(3) =>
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
                self.io
                    .write_all(&jpeg_bytes)
                    .map_err(|e| FlowError::from_encoder(e).at(here!()))?;
            }

            return Ok(EncodeResult {
                w: bitmap.w_i32(),
                h: bitmap.h_i32(),
                io_id: self.io.io_id(),
                bytes: ::imageflow_types::ResultBytes::Elsewhere,
                preferred_extension: "jpg".to_owned(),
                preferred_mime_type: "image/jpeg".to_owned(),
            });
        }

        #[cfg(feature = "zen-codecs")]
        if let EncodeMode::ZenPngQuantized { speed, quality, minimum_quality, max_deflate } =
            self.mode
        {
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
                    true,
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
                Some(1) => encode_config
                    .with_threading(zc::ThreadingPolicy::Sequential)
                    .with_max_threads(1),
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
                self.io
                    .write_all(&png_bytes)
                    .map_err(|e| FlowError::from_encoder(e).at(here!()))?;
            }

            return Ok(EncodeResult {
                w: w as i32,
                h: h as i32,
                io_id: self.io.io_id(),
                bytes: ::imageflow_types::ResultBytes::Elsewhere,
                preferred_extension: "png".to_owned(),
                preferred_mime_type: "image/png".to_owned(),
            });
        }

        #[cfg(feature = "zen-codecs")]
        if let EncodeMode::MozjpegRs { quality, progressive } = self.mode {
            use zc::encode::EncoderConfig as _;

            let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
            let bitmap = bitmaps.try_borrow(bitmap_key).map_err(|e| e.at(here!()))?;
            let src_alpha_meaningful = bitmap.alpha_meaningful();
            let (w, h) = (bitmap.w(), bitmap.h());
            let (src_slice, src_stride) = bitmap.as_strided();

            let effort = if progressive { 2 } else { 1 };
            let base_config = mozjpeg_rs::MozjpegEncoderConfig::new()
                .with_fidelity(Fidelity::codec_quality(f32::from(quality)))
                .with_generic_effort(effort);

            let stream_matte_plan = if src_alpha_meaningful {
                if let Some(m) = self.matte.as_ref()
                    && let Some(zpc_color) = opaque_matte_to_zenpixels_color(m)?
                {
                    Some(build_encode_row_plan(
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
                    src_alpha_meaningful,
                    self.matte.as_ref(),
                    false,
                    true,
                    true,
                    true,
                    false,
                    true,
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
                let bytes = encode_streaming_via_row_encoder(
                    job,
                    src_slice,
                    w,
                    h,
                    src_stride,
                    zenpixels::PixelFormat::RGB8_SRGB,
                    row_plan,
                    c.current_security().max_threads,
                    "jpg",
                )?;
                Self::write_vec(&mut self.io, bytes)?;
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
                src_alpha_meaningful,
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
            let ps =
                zenpixels::PixelView::new(pixels.as_ref(), w, h, stride, fmt).map_err(|e| {
                    FlowError::from_at_error(ErrorKind::ImageEncodingError, "pixel view", &e)
                })?;
            let output = run_pooled(c.current_security().max_threads, move || encoder.encode(ps))
                .map_err(|e| {
                map_codec_error(ErrorKind::ImageEncodingError, "jpg encode", &*e)
            })?;

            Self::write_output(&mut self.io, output)?;

            return Ok(EncodeResult {
                w: w as i32,
                h: h as i32,
                io_id: self.io.io_id(),
                bytes: ::imageflow_types::ResultBytes::Elsewhere,
                preferred_extension: "jpg".to_owned(),
                preferred_mime_type: "image/jpeg".to_owned(),
            });
        }

        // ── Zencodec path (WebP, GIF, JXL, AVIF, PNG, BMP) ──
        let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
        let bitmap = bitmaps.try_borrow(bitmap_key).map_err(|e| e.at(here!()))?;
        let src_alpha_meaningful = bitmap.alpha_meaningful();

        let (w, h) = (bitmap.w(), bitmap.h());
        let (src_slice, src_stride) = bitmap.as_strided();

        // Pre-flight encode memory gate: codec working-set estimate + source buffer + any private copy.
        if let (EncodeMode::Zencodec(config), Some(policy)) =
            (&self.mode, c.current_security().mem_budget_policy.as_ref())
        {
            let chars =
                zc::estimate::ImageCharacteristics::new(w, h, zenpixels::PixelFormat::RGBA8_SRGB);
            let mut env = zc::estimate::ComputeEnvironment::host();
            if let Some(n) = c.current_security().max_threads {
                env = env.with_cores(n as usize);
            }
            let est = config.estimate_encode_resources(&chars, &env);
            let use_rgba =
                config.supported_pixel_formats().contains(&zenpixels::PixelFormat::RGBA8_SRGB);
            let use_rgbx = !self.force_rgba32
                && config.supported_pixel_formats().contains(&zenpixels::PixelFormat::RGBX8_SRGB);
            let use_rgb8 = !self.force_rgba32
                && config.supported_pixel_formats().contains(&zenpixels::PixelFormat::RGB8_SRGB);
            let can_stream_rows = !self.supports_animation && config.capabilities().push_rows();
            let copy_bytes = predicted_prepare_copy_bytes(
                w,
                h,
                src_alpha_meaningful,
                self.matte.as_ref(),
                self.force_rgb24,
                use_rgba,
                use_rgbx,
                use_rgb8,
                config.capabilities().native_alpha(),
                can_stream_rows,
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
        let config = zencodec_config(&self.mode);
        let use_rgba =
            config.supported_pixel_formats().contains(&zenpixels::PixelFormat::RGBA8_SRGB);
        let use_rgbx = !self.force_rgba32
            && config.supported_pixel_formats().contains(&zenpixels::PixelFormat::RGBX8_SRGB);
        let use_rgb8 = !self.force_rgba32
            && config.supported_pixel_formats().contains(&zenpixels::PixelFormat::RGB8_SRGB);
        let apply_matte_now = self.matte.is_some() && src_alpha_meaningful;
        let opaque_matte = if apply_matte_now {
            opaque_matte_to_zenpixels_color(self.matte.as_ref().unwrap())?
        } else {
            None
        };
        let effective_alpha_meaningful = if self.force_rgb24 {
            false
        } else if let Some(m) = self.matte.as_ref() {
            if src_alpha_meaningful {
                !m.is_opaque()
            } else {
                false
            }
        } else {
            src_alpha_meaningful
        };
        let make_opaque = !effective_alpha_meaningful;
        let needs_alpha_fill =
            make_opaque && config.capabilities().native_alpha() && !self.force_rgb24;
        let can_borrow_zero_copy = (!apply_matte_now && make_opaque && use_rgbx)
            || (!apply_matte_now
                && !self.force_rgb24
                && use_rgba
                && (!needs_alpha_fill
                    || all_alpha_opaque_strided(src_slice, w as usize, h as usize, src_stride)));

        // Stream directly through zpc RowPlan -> DynRowEncoder whenever a private copy
        // would otherwise be allocated and the codec supports push_rows (e.g., zenpng,
        // zenjxl, zenbitmaps), eliminating the full-frame 36-48 MiB matte/strip copy.
        if !can_borrow_zero_copy
            && config.capabilities().push_rows()
            && (!apply_matte_now || opaque_matte.is_some())
        {
            let (plan_dst_fmt, decl_fmt) = if self.force_rgb24 || (make_opaque && use_rgb8) {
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

            let row_plan = build_encode_row_plan(src_alpha_meaningful, opaque_matte, plan_dst_fmt)?;
            let mut job = config.dyn_job();
            job.set_pulse(SharedPulse::new(StopOnly::new(c.cancellation_token())));
            if let Some(limits) = encode_limits_capped(c.current_security(), w, h) {
                job.set_limits(limits);
            }
            let bytes = encode_streaming_via_row_encoder(
                job,
                src_slice,
                w,
                h,
                src_stride,
                decl_fmt,
                row_plan,
                c.current_security().max_threads,
                self.preferred_extension,
            )?;
            Self::write_vec(&mut self.io, bytes)?;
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
            src_alpha_meaningful,
            self.matte.as_ref(),
            self.force_rgb24,
            use_rgba,
            use_rgbx,
            use_rgb8,
            config.capabilities().native_alpha(),
        )?;

        let mut job = config.dyn_job();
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

#[cfg(all(test, feature = "zen-codecs"))]
mod regression_tests {
    use super::*;
    use imageflow_types as s;

    fn decode_first_pixel_rgba(bytes: &[u8]) -> (u8, u8, u8, u8) {
        let mut ctx = Context::create().unwrap();
        ctx.add_copied_input_buffer(0, bytes).unwrap();
        let bitmap_key = {
            let mut codec = ctx.get_codec(0).unwrap();
            codec.ensure_decoder(&ctx).unwrap().read_frame(&ctx).unwrap()
        };
        let bitmaps = ctx.borrow_bitmaps().unwrap();
        let bm = bitmaps.try_borrow(bitmap_key).unwrap();
        let px = &bm.as_strided().0[..4];
        (px[0], px[1], px[2], px[3])
    }

    #[test]
    fn multi_output_mozjpeg_and_png_do_not_mutate_shared_bitmap_channels() {
        // Encode ONE opaque red canvas to TWO Mozjpeg outputs AND a PNG output
        // in the same graph. Previously mozjpeg-rs ran bgra_to_rgba_inplace_strided
        // on the shared bitmap, flipping red -> blue on sibling outputs.
        let mut ctx = Context::create().unwrap();
        let mut nodes = std::collections::HashMap::new();
        nodes.insert(
            "0".to_owned(),
            s::Node::CreateCanvas {
                format: s::PixelFormat::Bgra32,
                w: 16,
                h: 16,
                color: s::Color::Srgb(s::ColorSrgb::Hex("ff0000ff".to_owned())),
            },
        );
        nodes.insert(
            "1".to_owned(),
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Mozjpeg {
                    quality: Some(95),
                    progressive: Some(false),
                    matte: None,
                },
            },
        );
        nodes.insert(
            "2".to_owned(),
            s::Node::Encode {
                io_id: 2,
                preset: s::EncoderPreset::Mozjpeg {
                    quality: Some(95),
                    progressive: Some(false),
                    matte: None,
                },
            },
        );
        nodes.insert(
            "3".to_owned(),
            s::Node::Encode {
                io_id: 3,
                preset: s::EncoderPreset::Libpng {
                    depth: None,
                    matte: None,
                    zlib_compression: None,
                },
            },
        );
        let req = s::Build001 {
            builder_config: None,
            io: vec![
                s::IoObject {
                    io_id: 1,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                },
                s::IoObject {
                    io_id: 2,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                },
                s::IoObject {
                    io_id: 3,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                },
            ],
            framewise: s::Framewise::Graph(s::Graph {
                nodes,
                edges: vec![
                    s::Edge { from: 0, to: 1, kind: s::EdgeKind::Input },
                    s::Edge { from: 0, to: 2, kind: s::EdgeKind::Input },
                    s::Edge { from: 0, to: 3, kind: s::EdgeKind::Input },
                ],
            }),
        };
        ctx.build_inner(req).unwrap();

        for (io_id, label) in [(1, "first mozjpeg"), (2, "second mozjpeg"), (3, "sibling png")] {
            let bytes = ctx.take_output_buffer(io_id).unwrap();
            let (r, g, b, _a) = decode_first_pixel_rgba(&bytes);
            assert!(
                r > 200 && g < 40 && b < 40,
                "{label} corrupted color (expected red, got r={r} g={g} b={b})"
            );
        }
    }

    #[test]
    fn animated_gif_to_still_png_has_no_trailing_bytes_and_matches_buffer_vs_file() {
        // Build a 2-frame animated GIF: frame 0 = red, frame 1 = blue.
        let mut gif_ctx = Context::create().unwrap();
        let gif_bytes = {
            let config = zengif::GifEncoderConfig::new();
            use zc::encode::{DynEncoderConfig, EncodeJob as _};
            let job = config.dyn_job();
            let mut enc = job.into_animation_frame_encoder().unwrap();
            // Frame 0: noisy-ish red/yellow checkerboard (larger compressed PNG)
            let mut f0 = vec![0u8; 16 * 16 * 4];
            for (i, px) in f0.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                px[0] = 240;
                px[1] = 20;
                px[2] = ((i * 37) % 256) as u8;
                px[3] = 255;
            }
            // Frame 1: flat blue (smaller compressed PNG)
            let mut f1 = vec![0u8; 16 * 16 * 4];
            for px in f1.as_chunks_mut::<4>().0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 255;
                px[3] = 255;
            }
            let pv0 =
                zenpixels::PixelView::new(&f0, 16, 16, 64, zenpixels::PixelFormat::RGBA8_SRGB)
                    .unwrap();
            let pv1 =
                zenpixels::PixelView::new(&f1, 16, 16, 64, zenpixels::PixelFormat::RGBA8_SRGB)
                    .unwrap();
            enc.push_frame(pv0, FrameDuration::from_millis(50), None).unwrap();
            enc.push_frame(pv1, FrameDuration::from_millis(50), None).unwrap();
            let _ = &mut gif_ctx;
            enc.finish(None).unwrap().into_vec()
        };

        // Encode animated GIF -> still PNG in memory buffer
        let mut ctx_buf = Context::create().unwrap();
        ctx_buf.add_copied_input_buffer(0, &gif_bytes).unwrap();
        let build_steps = |out_io: s::IoEnum| s::Build001 {
            builder_config: None,
            io: vec![s::IoObject { io_id: 1, direction: s::IoDirection::Out, io: out_io }],
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Libpng {
                        depth: None,
                        matte: None,
                        zlib_compression: None,
                    },
                },
            ]),
        };
        ctx_buf.build_inner(build_steps(s::IoEnum::OutputBuffer)).unwrap();
        let buf_png = ctx_buf.take_output_buffer(1).unwrap();

        // Encode the exact same animated GIF -> still PNG to a file
        let tmp_path = std::env::temp_dir()
            .join(format!("imageflow_still_frame_parity_{}.png", std::process::id()));
        let mut ctx_file = Context::create().unwrap();
        ctx_file.set_allow_io_filename(true);
        ctx_file.add_copied_input_buffer(0, &gif_bytes).unwrap();
        ctx_file
            .build_inner(build_steps(s::IoEnum::Filename(tmp_path.to_string_lossy().into_owned())))
            .unwrap();
        let file_png = std::fs::read(&tmp_path).unwrap();
        let _ = std::fs::remove_file(&tmp_path);

        assert_eq!(buf_png, file_png, "buffer and file PNG outputs must be byte-identical");
        // Verify PNG ends right after IEND chunk (12-byte chunk: 0 len + "IEND" + 4-byte CRC).
        let iend_pos =
            buf_png.windows(4).position(|w| w == b"IEND").expect("valid PNG must contain IEND");
        assert_eq!(iend_pos + 8, buf_png.len(), "no trailing bytes allowed past IEND");
        let (r, _g, b, _a) = decode_first_pixel_rgba(&buf_png);
        assert!(r > 200 && b < 40, "still PNG must contain frame 0 (red), got r={r} b={b}");
    }

    #[test]
    fn lossless_png_to_webp_lossless_keep_preserves_lossless_vp8l() {
        // Encode an opaque PNG first
        let mut ctx1 = Context::create().unwrap();
        ctx1.build_inner(s::Build001 {
            builder_config: None,
            io: vec![s::IoObject {
                io_id: 1,
                direction: s::IoDirection::Out,
                io: s::IoEnum::OutputBuffer,
            }],
            framewise: s::Framewise::Steps(vec![
                s::Node::CreateCanvas {
                    format: s::PixelFormat::Bgra32,
                    w: 16,
                    h: 16,
                    color: s::Color::Srgb(s::ColorSrgb::Hex("123456ff".to_owned())),
                },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Libpng {
                        depth: None,
                        matte: None,
                        zlib_compression: None,
                    },
                },
            ]),
        })
        .unwrap();
        let png = ctx1.take_output_buffer(1).unwrap();

        // Check ImageInfo reports lossless=true for PNG
        let mut ctx2 = Context::create().unwrap();
        ctx2.add_copied_input_buffer(0, &png).unwrap();
        let info = ctx2.get_unscaled_rotated_image_info(0).unwrap();
        assert!(info.lossless, "PNG must report lossless=true");

        // Transcode PNG -> WebP with lossless=keep
        ctx2.build_inner(s::Build001 {
            builder_config: None,
            io: vec![s::IoObject {
                io_id: 1,
                direction: s::IoDirection::Out,
                io: s::IoEnum::OutputBuffer,
            }],
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Format {
                        format: s::OutputImageFormat::Webp,
                        quality_profile: None,
                        quality_profile_dpr: None,
                        matte: None,
                        lossless: Some(s::BoolKeep::Keep),
                        allow: None,
                        encoder_hints: None,
                    },
                },
            ]),
        })
        .unwrap();
        let webp = ctx2.take_output_buffer(1).unwrap();
        assert!(
            webp.windows(4).any(|w| w == b"VP8L"),
            "format=webp&lossless=keep on PNG must emit lossless VP8L"
        );
        // And probing that lossless WebP must also report lossless=true
        let mut ctx3 = Context::create().unwrap();
        ctx3.add_copied_input_buffer(0, &webp).unwrap();
        assert!(ctx3.get_unscaled_rotated_image_info(0).unwrap().lossless);
    }

    #[test]
    fn translucent_matte_preserves_alpha_and_png24_strips_alpha() {
        // 1. Translucent 50% red matte over transparent canvas -> alpha ~128 preserved in PNG32
        let mut ctx = Context::create().unwrap();
        ctx.enabled_codecs.encoders.retain(|e| *e == crate::codecs::NamedEncoders::ZenPngEncoder);
        ctx.build_inner(s::Build001 {
            builder_config: None,
            io: vec![
                s::IoObject {
                    io_id: 1,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                },
                s::IoObject {
                    io_id: 2,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                },
            ],
            framewise: s::Framewise::Graph(s::Graph {
                nodes: [
                    (
                        "0".to_owned(),
                        s::Node::CreateCanvas {
                            format: s::PixelFormat::Bgra32,
                            w: 8,
                            h: 8,
                            color: s::Color::Srgb(s::ColorSrgb::Hex("00000000".to_owned())),
                        },
                    ),
                    (
                        "1".to_owned(),
                        s::Node::Encode {
                            io_id: 1,
                            preset: s::EncoderPreset::Libpng {
                                depth: Some(s::PngBitDepth::Png32),
                                matte: Some(s::Color::Srgb(s::ColorSrgb::Hex(
                                    "ff000080".to_owned(),
                                ))),
                                zlib_compression: None,
                            },
                        },
                    ),
                    (
                        "2".to_owned(),
                        s::Node::Encode {
                            io_id: 2,
                            preset: s::EncoderPreset::Libpng {
                                depth: Some(s::PngBitDepth::Png24),
                                matte: Some(s::Color::Srgb(s::ColorSrgb::Hex(
                                    "00ff00ff".to_owned(),
                                ))),
                                zlib_compression: Some(1),
                            },
                        },
                    ),
                ]
                .into_iter()
                .collect(),
                edges: vec![
                    s::Edge { from: 0, to: 1, kind: s::EdgeKind::Input },
                    s::Edge { from: 0, to: 2, kind: s::EdgeKind::Input },
                ],
            }),
        })
        .unwrap();

        let png32 = ctx.take_output_buffer(1).unwrap();
        let (r, _g, _b, a) = decode_first_pixel_rgba(&png32);
        assert!(r > 200 && a > 100 && a < 160, "expected partial alpha red, got r={r} a={a}");

        let png24 = ctx.take_output_buffer(2).unwrap();
        // Png24 must strip alpha (color type must not be 4 or 6, no tRNS chunk,
        // and decoding reports opaque Bgr32).
        assert!(
            png24[25] != 4 && png24[25] != 6 && !png24.windows(4).any(|w| w == b"tRNS"),
            "Png24 must omit alpha channel (IHDR color type={})",
            png24[25]
        );
        let mut probe_ctx = Context::create().unwrap();
        probe_ctx
            .enabled_codecs
            .decoders
            .retain(|d| *d == crate::codecs::NamedDecoders::ZenPngDecoder);
        probe_ctx.add_copied_input_buffer(0, &png24).unwrap();
        assert_eq!(
            probe_ctx.get_unscaled_rotated_image_info(0).unwrap().frame_decodes_into,
            s::PixelFormat::Bgr32
        );
    }

    #[test]
    fn webp_animation_preserves_exact_millisecond_frame_durations() {
        // Build a 2-frame animated WebP with 17 ms and 9 ms frame durations.
        let config = zenwebp::zencodec::WebpEncoderConfig::lossless();
        use zc::encode::{DynEncoderConfig, EncodeJob as _};
        let mut enc = config.dyn_job().into_animation_frame_encoder().unwrap();
        let red: Vec<u8> = [255u8, 0, 0, 255].repeat(8 * 8);
        let blue: Vec<u8> = [0u8, 0, 255, 255].repeat(8 * 8);
        enc.push_frame(
            zenpixels::PixelView::new(&red, 8, 8, 32, zenpixels::PixelFormat::RGBA8_SRGB).unwrap(),
            FrameDuration::from_millis(17),
            None,
        )
        .unwrap();
        enc.push_frame(
            zenpixels::PixelView::new(&blue, 8, 8, 32, zenpixels::PixelFormat::RGBA8_SRGB).unwrap(),
            FrameDuration::from_millis(9),
            None,
        )
        .unwrap();
        let src_webp = enc.finish(None).unwrap().into_vec();

        // Roundtrip through Imageflow WebP -> WebP
        let mut ctx = Context::create().unwrap();
        ctx.enabled_codecs.decoders.retain(|d| *d == crate::codecs::NamedDecoders::ZenWebPDecoder);
        ctx.enabled_codecs.encoders.retain(|e| *e == crate::codecs::NamedEncoders::ZenWebPEncoder);
        ctx.add_copied_input_buffer(0, &src_webp).unwrap();
        ctx.build_inner(s::Build001 {
            builder_config: None,
            io: vec![s::IoObject {
                io_id: 1,
                direction: s::IoDirection::Out,
                io: s::IoEnum::OutputBuffer,
            }],
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Encode { io_id: 1, preset: s::EncoderPreset::WebPLossless },
            ]),
        })
        .unwrap();
        let out_webp = ctx.take_output_buffer(1).unwrap();

        // Parse ANMF chunk durations (bytes 12..15 of each ANMF payload, 24-bit LE ms).
        let mut durations = Vec::new();
        let mut off = 12usize;
        while off + 8 <= out_webp.len() {
            let fourcc = &out_webp[off..off + 4];
            let sz = u32::from_le_bytes(out_webp[off + 4..off + 8].try_into().unwrap()) as usize;
            if fourcc == b"ANMF" && off + 8 + 15 <= out_webp.len() {
                let p = &out_webp[off + 8..];
                let d = u32::from(p[12]) | (u32::from(p[13]) << 8) | (u32::from(p[14]) << 16);
                durations.push(d);
            }
            off += 8 + sz + (sz & 1);
        }
        assert_eq!(durations, vec![17, 9], "WebP animation durations must stay exact ms");
    }

    #[test]
    fn zlib_compression_negative_one_means_default_not_uncompressed() {
        let encode_with = |level: Option<i32>| -> Vec<u8> {
            let mut ctx = Context::create().unwrap();
            ctx.add_output_buffer(1).unwrap();
            ctx.execute_1(s::Execute001 {
                graph_recording: Some(s::Build001GraphRecording::off()),
                security: None,
                job_options: None,
                framewise: s::Framewise::Steps(vec![
                    s::Node::CreateCanvas {
                        w: 64,
                        h: 64,
                        format: s::PixelFormat::Bgra32,
                        color: s::Color::Srgb(s::ColorSrgb::Hex("228844ff".to_owned())),
                    },
                    s::Node::Encode {
                        io_id: 1,
                        preset: s::EncoderPreset::Libpng {
                            depth: Some(s::PngBitDepth::Png32),
                            matte: None,
                            zlib_compression: level,
                        },
                    },
                ]),
            })
            .unwrap();
            ctx.take_output_buffer(1).unwrap()
        };

        let default_bytes = encode_with(None);
        let neg_one_bytes = encode_with(Some(-1));
        let stored_bytes = encode_with(Some(0));

        assert_eq!(neg_one_bytes, default_bytes, "zlib_compression=-1 must match default");
        assert!(
            neg_one_bytes.len() * 4 < stored_bytes.len(),
            "zlib_compression=-1 ({}) must compress unlike 0 ({})",
            neg_one_bytes.len(),
            stored_bytes.len()
        );
    }

    #[test]
    fn native_jpeg_mem_budget_counts_private_alpha_matte_copy() {
        // 64x64 RGBA = 16384 B source buffer + 32-row streaming RGB8 matte strip
        // (64 * 32 * 3 = 6144 B) = 22528 B estimated working set (down from 32768 B
        // when a full-frame 4bpp matte copy was allocated).
        // A ceiling of 24000 B now succeeds; a ceiling of 20000 B (< 22528 B) still
        // rejects once the streaming strip budget is counted.
        let run_with_budget = |budget: u64| {
            let mut ctx = Context::create().unwrap();
            ctx.enabled_codecs
                .encoders
                .retain(|e| *e == crate::codecs::NamedEncoders::ZenJpegEncoder);
            let mut policy = s::MemBudgetPolicy::default();
            policy.require_est_bytes_below = Some(budget);
            ctx.security.mem_budget_policy = Some(Box::new(policy));
            ctx.add_output_buffer(1).unwrap();

            let res = ctx.execute_1(s::Execute001 {
                graph_recording: Some(s::Build001GraphRecording::off()),
                security: None,
                job_options: None,
                framewise: s::Framewise::Steps(vec![
                    s::Node::CreateCanvas {
                        w: 64,
                        h: 64,
                        format: s::PixelFormat::Bgra32,
                        color: s::Color::Srgb(s::ColorSrgb::Hex("ff000080".to_owned())),
                    },
                    s::Node::Encode {
                        io_id: 1,
                        preset: s::EncoderPreset::Mozjpeg {
                            quality: Some(85),
                            progressive: Some(false),
                            matte: None,
                        },
                    },
                ]),
            });
            res.map(|_| ctx.take_output_buffer(1).unwrap())
        };

        let ok_bytes =
            run_with_budget(24_000).expect("24000 B budget fits 22528 B streaming strip");
        assert!(ok_bytes.starts_with(&[0xFF, 0xD8]), "expected valid JPEG output");

        let err = run_with_budget(20_000).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ImageEncodingError);
        assert!(err.message.contains("memory budget"), "unexpected error: {}", err.message);
    }

    #[test]
    fn encode_limits_do_not_clamp_memory_to_4bpp_and_wire_sequential_threading() {
        let mut sec = s::ExecutionSecurity::sane_defaults();
        sec.max_threads = Some(1);
        let limits =
            super::super::zen_decoder::encode_limits_from_security(&sec).expect("limits present");
        assert!(limits.max_pixels.is_some(), "max_pixels must still be populated");
        assert_eq!(
            limits.max_memory_bytes, None,
            "dimension limits must not clamp codec working-set max_memory_bytes to 4 B/px"
        );
        assert_eq!(limits.threading(), zc::ThreadingPolicy::Sequential);

        // Explicit MemBudgetPolicy still enforces a runtime max_memory_bytes ceiling.
        let mut policy = s::MemBudgetPolicy::default();
        policy.require_tracked_bytes_below = Some(50_000_000);
        sec.mem_budget_policy = Some(Box::new(policy));
        let capped = encode_limits_capped(&sec, 100, 100).expect("capped limits present");
        assert_eq!(capped.max_memory_bytes, Some(50_000_000 - 40_000));
    }

    #[test]
    fn prepare_encoder_pixels_zero_copy_rgbx_and_single_pass_rgb24_matte() {
        // Opaque strided RGBA with already-0xFF alpha
        let stride = 8 * 4;
        let mut src = vec![0u8; stride * 2];
        for y in 0..2 {
            for x in 0..4 {
                let o = y * stride + x * 4;
                src[o..o + 4].copy_from_slice(&[30, 20, 10, 255]);
            }
        }
        // Opaque + use_rgbx => zero-copy RGBX8_SRGB
        let (cow, st, fmt) =
            prepare_encoder_pixels(&src, 4, 2, stride, false, None, false, true, true, true, true)
                .unwrap();
        assert!(matches!(cow, std::borrow::Cow::Borrowed(_)));
        assert_eq!(st, stride);
        assert_eq!(fmt, zenpixels::PixelFormat::RGBX8_SRGB);

        // Opaque + !use_rgbx (e.g. explicit Png32) with all-0xFF alpha => zero-copy RGBA8_SRGB
        let (cow, st, fmt) = prepare_encoder_pixels(
            &src, 4, 2, stride, false, None, false, true, false, false, true,
        )
        .unwrap();
        assert!(matches!(cow, std::borrow::Cow::Borrowed(_)));
        assert_eq!(st, stride);
        assert_eq!(fmt, zenpixels::PixelFormat::RGBA8_SRGB);

        // Single-pass force_rgb24 with opaque matte compositing via zenpixels-convert RowPlan
        let mut semi = vec![0u8; stride * 2];
        for y in 0..2 {
            for x in 0..4 {
                let o = y * stride + x * 4;
                // RGBA: R=200, G=100, B=0, A=128 over white matte (255,255,255)
                semi[o..o + 4].copy_from_slice(&[200, 100, 0, 128]);
            }
        }
        let white = s::Color::Srgb(s::ColorSrgb::Hex("FFFFFFFF".to_owned()));
        let (rgb, rgb_st, rgb_fmt) = prepare_encoder_pixels(
            &semi,
            4,
            2,
            stride,
            true,
            Some(&white),
            true,
            true,
            true,
            true,
            true,
        )
        .unwrap();
        assert_eq!(rgb_st, 12);
        assert_eq!(rgb_fmt, zenpixels::PixelFormat::RGB8_SRGB);
        // Exact IEC linear-sRGB blend via zpc matches legacy 16K LUT within <=1 LSB.
        let mut expected = vec![200u8, 100, 0, 128];
        crate::graphics::blend::apply_matte_rgba_bytes(&mut expected, white).unwrap();
        for ch in 0..3 {
            assert!(
                rgb[ch].abs_diff(expected[ch]) <= 1,
                "ch {ch}: zpc={} vs lut={}",
                rgb[ch],
                expected[ch]
            );
        }
    }

    #[test]
    fn png24_with_matte_matches_png32_with_matte_linear_light_exact() {
        let orange = s::Color::Srgb(s::ColorSrgb::Hex("FF8822FF".to_owned()));
        let encode_with_depth = |depth: s::PngBitDepth| -> Vec<u8> {
            let mut ctx = Context::create().unwrap();
            ctx.add_output_buffer(1).unwrap();
            ctx.execute_1(s::Execute001 {
                graph_recording: Some(s::Build001GraphRecording::off()),
                security: None,
                job_options: None,
                framewise: s::Framewise::Steps(vec![
                    s::Node::CreateCanvas {
                        w: 16,
                        h: 16,
                        format: s::PixelFormat::Bgra32,
                        color: s::Color::Srgb(s::ColorSrgb::Hex("12788CDC".to_owned())),
                    },
                    s::Node::Encode {
                        io_id: 1,
                        preset: s::EncoderPreset::Libpng {
                            depth: Some(depth),
                            matte: Some(orange.clone()),
                            zlib_compression: Some(1),
                        },
                    },
                ]),
            })
            .unwrap();
            ctx.take_output_buffer(1).unwrap()
        };

        let png24 = encode_with_depth(s::PngBitDepth::Png24);
        let png32 = encode_with_depth(s::PngBitDepth::Png32);
        let p24 = decode_first_pixel_rgba(&png24);
        let p32 = decode_first_pixel_rgba(&png32);
        assert_eq!((p24.0, p24.1, p24.2), (p32.0, p32.1, p32.2));
        // Linear-RGB blend of (18, 120, 140, 220) over (255, 136, 34, 255) yields R~105 (not 51).
        assert!(p24.0 > 95, "Png24 matte must blend in LinearRGB, got {p24:?}");
    }

    #[test]
    fn libjpeg_turbo_default_quality_and_annex_k_evalchroma_parity() {
        // Build a 64x64 sharp red-on-blue UI pattern that stresses chroma subsampling.
        let mut rgba = vec![0u8; 64 * 64 * 4];
        for y in 0..64usize {
            for x in 0..64usize {
                let px = if (x as isize - y as isize).abs() <= 1 || (y == 32 && x % 2 == 0) {
                    [248u8, 30, 15, 255]
                } else {
                    [20, 60, 220, 255]
                };
                let o = (y * 64 + x) * 4;
                rgba[o..o + 4].copy_from_slice(&px);
            }
        }
        let src_png = zenpng::encode_rgba8(64, 64, &rgba).unwrap().into_vec();

        let encode = |preset: s::EncoderPreset| -> Vec<u8> {
            let mut ctx = Context::create().unwrap();
            ctx.add_copied_input_buffer(0, &src_png).unwrap();
            ctx.add_output_buffer(1).unwrap();
            ctx.execute_1(s::Execute001 {
                graph_recording: Some(s::Build001GraphRecording::off()),
                security: None,
                job_options: None,
                framewise: s::Framewise::Steps(vec![
                    s::Node::Decode { io_id: 0, commands: None },
                    s::Node::Encode { io_id: 1, preset },
                ]),
            })
            .unwrap();
            ctx.take_output_buffer(1).unwrap()
        };

        // 1. Default quality is 75 (matching legacy LibJPEGv6 & libjpeg-turbo).
        let q_none = encode(s::EncoderPreset::LibjpegTurbo {
            quality: None,
            progressive: None,
            optimize_huffman_coding: None,
            matte: None,
        });
        let q_75 = encode(s::EncoderPreset::LibjpegTurbo {
            quality: Some(75),
            progressive: Some(false),
            optimize_huffman_coding: Some(false),
            matte: None,
        });
        assert_eq!(q_none, q_75, "LibjpegTurbo default quality must match explicit q=75");

        // 2. optimize_huffman_coding toggle still strictly reduces size.
        let q80_nohuff = encode(s::EncoderPreset::LibjpegTurbo {
            quality: Some(80),
            progressive: Some(false),
            optimize_huffman_coding: Some(false),
            matte: None,
        });
        let q80_huff = encode(s::EncoderPreset::LibjpegTurbo {
            quality: Some(80),
            progressive: Some(false),
            optimize_huffman_coding: Some(true),
            matte: None,
        });
        assert!(
            q80_huff.len() < q80_nohuff.len(),
            "optimize_huffman=true ({}) must be smaller than false ({})",
            q80_huff.len(),
            q80_nohuff.len()
        );

        // 3. Sharp red diagonal at (32, 32) stays vivid red thanks to evalchroma 4:4:4 upgrade.
        let dec = zenjpeg::decoder::Decoder::new().decode(&q80_huff, enough::Unstoppable).unwrap();
        let rgb = dec.pixels_u8().unwrap();
        let o = (32 * 64 + 32) * 3;
        let (r, g, b) = (rgb[o], rgb[o + 1], rgb[o + 2]);
        assert!(
            r > 200 && g < 70 && b < 70,
            "LibjpegTurbo q80 smeared sharp red edge (missing evalchroma?): rgb=({r},{g},{b})"
        );
    }

    #[test]
    fn default_security_encodes_5mp_png_without_false_memory_limit_reject() {
        let mut ctx = Context::create().unwrap();
        ctx.add_output_buffer(1).unwrap();
        ctx.execute_1(s::Execute001 {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: None,
            job_options: None,
            framewise: s::Framewise::Steps(vec![
                s::Node::CreateCanvas {
                    w: 2400,
                    h: 2000,
                    format: s::PixelFormat::Bgra32,
                    color: s::Color::Srgb(s::ColorSrgb::Hex("336699ff".to_owned())),
                },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
                },
            ]),
        })
        .expect("4.8 MP PNG encode must succeed under sane_defaults (100 MP frame cap)");
        let out = ctx.take_output_buffer(1).unwrap();
        assert_eq!(&out[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn evalchroma_matted_streaming_matches_materialized_evalchroma() {
        let matte = zenpixels::Color::linear(
            [srgb_u8_to_linear(240), srgb_u8_to_linear(220), srgb_u8_to_linear(180)],
            zenpixels::Primaries::Bt709,
        );
        let plan =
            build_encode_row_plan(true, Some(matte), zenpixels::PixelFormat::RGB8_SRGB).unwrap();
        let max_s = evalchroma::PixelSize { cb: (2, 2), cr: (2, 2) };

        let cases: &[(&str, usize, usize, usize, bool)] = &[
            ("small_ui", 16, 16, 20 * 4, true),
            ("sharp_ui_64x64", 64, 64, 68 * 4, true),
            ("smooth_photo_96x64", 96, 64, 100 * 4, false),
            ("tall_160_ui", 32, 160, 36 * 4, true),
            ("tall_160_photo", 32, 160, 32 * 4, false),
        ];

        for &(label, w, h, stride, sharp) in cases {
            let mut src = vec![0u8; stride * h];
            for y in 0..h {
                for x in 0..w {
                    let o = y * stride + x * 4;
                    let px = if sharp {
                        if (x as isize - y as isize).abs() <= 1 || (y % 7 == 0 && x % 2 == 0) {
                            [250u8, 20, 10, 200]
                        } else {
                            [15, 50, 230, 128]
                        }
                    } else {
                        [
                            ((x * 255) / w.max(1)) as u8,
                            ((y * 255) / h.max(1)) as u8,
                            120,
                            ((x + y) % 256) as u8,
                        ]
                    };
                    src[o..o + 4].copy_from_slice(&px);
                }
            }

            let mut materialized = vec![0u8; w * h * 3];
            for y in 0..h {
                plan.convert_row(
                    &src[y * stride..y * stride + w * 4],
                    &mut materialized[y * w * 3..(y + 1) * w * 3],
                    w as u32,
                )
                .unwrap();
            }
            let rgb_px: &[rgb::RGB8] = bytemuck::cast_slice(&materialized);
            let img_ref = imgref::ImgRef::new(rgb_px, w, h);

            for &q in &[40.0f32, 75.0, 85.0, 95.0] {
                let expected = evalchroma::adjust_sampling(img_ref, max_s, q).subsampling;
                let actual =
                    evalchroma_matted_subsampling(&src, w, h, stride, &plan, max_s, q).unwrap();
                assert_eq!(actual, expected, "evalchroma mismatch on {label} ({w}x{h}) q={q}");
            }
        }
    }

    #[test]
    fn streaming_zpc_matte_encodes_all_formats_without_mutating_shared_bitmap() {
        let orange = s::Color::Srgb(s::ColorSrgb::Hex("FF8020FF".to_owned()));
        let semi_teal = s::Color::Srgb(s::ColorSrgb::Hex("20C0A080".to_owned()));
        let presets: Vec<(&str, s::EncoderPreset, bool)> = vec![
            (
                "libjpeg_turbo",
                s::EncoderPreset::LibjpegTurbo {
                    quality: Some(90),
                    progressive: Some(false),
                    optimize_huffman_coding: Some(true),
                    matte: Some(orange.clone()),
                },
                true,
            ),
            (
                "mozjpeg",
                s::EncoderPreset::Mozjpeg {
                    quality: Some(90),
                    progressive: Some(true),
                    matte: Some(orange.clone()),
                },
                true,
            ),
            (
                "png24",
                s::EncoderPreset::Libpng {
                    depth: Some(s::PngBitDepth::Png24),
                    matte: Some(orange.clone()),
                    zlib_compression: Some(1),
                },
                true,
            ),
            (
                "png32",
                s::EncoderPreset::Libpng {
                    depth: Some(s::PngBitDepth::Png32),
                    matte: Some(orange.clone()),
                    zlib_compression: Some(1),
                },
                true,
            ),
            (
                "format_png_opaque_matte",
                s::EncoderPreset::Format {
                    format: s::OutputImageFormat::Png,
                    quality_profile: Some(s::QualityProfile::Lossless),
                    quality_profile_dpr: None,
                    matte: Some(orange.clone()),
                    lossless: Some(s::BoolKeep::True),
                    allow: None,
                    encoder_hints: None,
                },
                true,
            ),
            (
                "format_webp_opaque_matte",
                s::EncoderPreset::Format {
                    format: s::OutputImageFormat::Webp,
                    quality_profile: Some(s::QualityProfile::Lossless),
                    quality_profile_dpr: None,
                    matte: Some(orange.clone()),
                    lossless: Some(s::BoolKeep::True),
                    allow: None,
                    encoder_hints: None,
                },
                true,
            ),
            (
                "format_jxl_opaque_matte",
                s::EncoderPreset::Format {
                    format: s::OutputImageFormat::Jxl,
                    quality_profile: Some(s::QualityProfile::Lossless),
                    quality_profile_dpr: None,
                    matte: Some(orange.clone()),
                    lossless: Some(s::BoolKeep::True),
                    allow: None,
                    encoder_hints: None,
                },
                true,
            ),
            (
                "format_avif_opaque_matte",
                s::EncoderPreset::Format {
                    format: s::OutputImageFormat::Avif,
                    quality_profile: Some(s::QualityProfile::High),
                    quality_profile_dpr: None,
                    matte: Some(orange.clone()),
                    lossless: None,
                    allow: None,
                    encoder_hints: None,
                },
                true,
            ),
            (
                "format_gif_opaque_matte",
                s::EncoderPreset::Format {
                    format: s::OutputImageFormat::Gif,
                    quality_profile: None,
                    quality_profile_dpr: None,
                    matte: Some(orange.clone()),
                    lossless: None,
                    allow: None,
                    encoder_hints: None,
                },
                true,
            ),
            (
                "png_semialpha_matte",
                s::EncoderPreset::Libpng {
                    depth: None,
                    matte: Some(semi_teal.clone()),
                    zlib_compression: Some(1),
                },
                false,
            ),
            (
                "webp_semialpha_matte",
                s::EncoderPreset::Format {
                    format: s::OutputImageFormat::Webp,
                    quality_profile: Some(s::QualityProfile::Lossless),
                    quality_profile_dpr: None,
                    matte: Some(semi_teal),
                    lossless: Some(s::BoolKeep::True),
                    allow: None,
                    encoder_hints: None,
                },
                false,
            ),
        ];

        for (label, preset, expect_opaque_orange) in presets {
            let mut ctx = Context::create().unwrap();
            ctx.add_output_buffer(1).unwrap();
            ctx.execute_1(s::Execute001 {
                graph_recording: Some(s::Build001GraphRecording::off()),
                security: None,
                job_options: None,
                framewise: s::Framewise::Steps(vec![
                    s::Node::CreateCanvas {
                        w: 16,
                        h: 16,
                        format: s::PixelFormat::Bgra32,
                        // Fully transparent pixel with dirty blue RGB
                        color: s::Color::Srgb(s::ColorSrgb::Hex("0000FF00".to_owned())),
                    },
                    s::Node::Encode { io_id: 1, preset },
                ]),
            })
            .unwrap_or_else(|e| panic!("{label}: encode failed: {e}"));
            let out = ctx.take_output_buffer(1).unwrap();
            let px = decode_first_pixel_rgba(&out);
            if expect_opaque_orange {
                assert!(
                    px.0 > 220 && px.1 > 90 && px.1 < 165 && px.2 < 70 && px.3 == 255,
                    "{label}: expected opaque orange matte (~255,128,32,255), got {px:?}"
                );
            } else {
                // Transparent pixel over semi-transparent teal (32, 192, 160, 128)
                assert!(
                    px.0 < 60 && px.1 > 160 && px.2 > 130 && px.3 > 100 && px.3 < 155,
                    "{label}: expected semi-transparent teal matte (~32,192,160,128), got {px:?}"
                );
            }
        }

        // Multi-output fan-out from ONE transparent canvas: JPEG (white matte) + PNG (orange matte) + PNG (no matte)
        let mut ctx = Context::create().unwrap();
        let mut nodes = std::collections::HashMap::new();
        nodes.insert(
            "0".to_owned(),
            s::Node::CreateCanvas {
                w: 16,
                h: 16,
                format: s::PixelFormat::Bgra32,
                color: s::Color::Srgb(s::ColorSrgb::Hex("10203000".to_owned())),
            },
        );
        nodes.insert(
            "1".to_owned(),
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Mozjpeg {
                    quality: Some(95),
                    progressive: Some(false),
                    matte: None,
                },
            },
        );
        nodes.insert(
            "2".to_owned(),
            s::Node::Encode {
                io_id: 2,
                preset: s::EncoderPreset::Libpng {
                    depth: Some(s::PngBitDepth::Png24),
                    matte: Some(orange),
                    zlib_compression: Some(1),
                },
            },
        );
        nodes.insert(
            "3".to_owned(),
            s::Node::Encode {
                io_id: 3,
                preset: s::EncoderPreset::Libpng {
                    depth: None,
                    matte: None,
                    zlib_compression: Some(1),
                },
            },
        );
        let req = s::Build001 {
            builder_config: None,
            io: vec![
                s::IoObject {
                    io_id: 1,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                },
                s::IoObject {
                    io_id: 2,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                },
                s::IoObject {
                    io_id: 3,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                },
            ],
            framewise: s::Framewise::Graph(s::Graph {
                nodes,
                edges: vec![
                    s::Edge { from: 0, to: 1, kind: s::EdgeKind::Input },
                    s::Edge { from: 0, to: 2, kind: s::EdgeKind::Input },
                    s::Edge { from: 0, to: 3, kind: s::EdgeKind::Input },
                ],
            }),
        };
        let (resp, res) = ctx.message("v1/build", &serde_json::to_vec(&req).unwrap());
        assert!(res.is_ok() && resp.status_code == 200, "multi-output failed: {:?}", resp);
        let p_jpg = decode_first_pixel_rgba(&ctx.take_output_buffer(1).unwrap());
        let p_png24 = decode_first_pixel_rgba(&ctx.take_output_buffer(2).unwrap());
        let p_png_alpha = decode_first_pixel_rgba(&ctx.take_output_buffer(3).unwrap());
        assert!(p_jpg.0 > 240 && p_jpg.1 > 240 && p_jpg.2 > 240, "JPEG white matte: {p_jpg:?}");
        assert_eq!(p_png24, (255, 128, 32, 255), "PNG24 orange matte");
        assert_eq!(p_png_alpha.3, 0, "sibling PNG must still see alpha=0: {p_png_alpha:?}");
    }
}
