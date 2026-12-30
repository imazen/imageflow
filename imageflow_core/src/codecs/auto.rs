use crate::for_other_imageflow_crates::preludes::external_without_std::*;
use crate::io::IoProxy;
use imageflow_types as s;
use imageflow_types::IoDirection;
use imageflow_types::*;
use std::any::Any;
use std::borrow::BorrowMut;
use std::ops::DerefMut;
use std::sync::*;
use uuid::Uuid;

use crate::codecs::Encoder;
use crate::{BitmapKey, Context, ErrorCategory, ErrorKind, FlowError, JsonResponse, Result};

pub(crate) fn create_encoder(
    c: &Context,
    io: IoProxy,
    preset: &s::EncoderPreset,
    bitmap_key: BitmapKey,
    decoder_io_ids: &[i32],
) -> Result<Box<dyn Encoder>> {
    let codec = match *preset {
        s::EncoderPreset::Auto {
            quality_profile,
            quality_profile_dpr,
            ref matte,
            lossless,
            allow,
        } => {
            let matte = matte.clone();
            let details = build_auto_encoder_details(
                c,
                preset,
                bitmap_key,
                decoder_io_ids,
                None,
                Some(quality_profile),
                quality_profile_dpr,
                matte,
                lossless,
                allow,
                None,
            )
            .map_err(|e| e.at(here!()))?;
            create_encoder_auto(c, io, bitmap_key, decoder_io_ids, details)
                .map_err(|e| e.at(here!()))?
        }
        s::EncoderPreset::Format {
            format,
            quality_profile,
            quality_profile_dpr,
            ref matte,
            lossless,
            allow,
            encoder_hints,
        } => {
            let matte = matte.clone();
            let details = build_auto_encoder_details(
                c,
                preset,
                bitmap_key,
                decoder_io_ids,
                Some(format),
                quality_profile,
                quality_profile_dpr,
                matte,
                lossless,
                allow,
                encoder_hints,
            )
            .map_err(|e| e.at(here!()))?;
            create_encoder_auto(c, io, bitmap_key, decoder_io_ids, details)
                .map_err(|e| e.at(here!()))?
        }
        s::EncoderPreset::Gif => {
            #[cfg(feature = "gif")]
            {
                let picked = c
                    .enabled_codecs
                    .preferred_or_first(crate::codecs::NamedEncoders::ZenGifEncoder, |e| e.is_gif())
                    .ok_or_else(|| {
                        nerror!(ErrorKind::CodecDisabledError, "No GIF encoder is enabled")
                    })?;
                let inner: Box<dyn Encoder> = match picked {
                    crate::codecs::NamedEncoders::ZenGifEncoder => Box::new(
                        crate::codecs::zen_encoder::ZenEncoder::create_gif(c, io, bitmap_key)
                            .map_err(|e| e.at(here!()))?,
                    ),
                    _ => unreachable!("is_gif() matched but no branch handled {:?}", picked),
                };
                inner
            }
            #[cfg(not(feature = "gif"))]
            {
                return Err(nerror!(
                    ErrorKind::CodecDisabledError,
                    "GIF encoding requires the 'gif' or 'zen-codecs' feature"
                ));
            }
        }
        s::EncoderPreset::Pngquant { speed, quality, minimum_quality, maximum_deflate } => {
            #[cfg(all(
                any(not(feature = "c-codecs"), feature = "forbid-c"),
                not(feature = "zen-codecs")
            ))]
            {
                let _ = (speed, quality, minimum_quality, maximum_deflate);
                return Err(nerror!(
                    ErrorKind::CodecDisabledError,
                    "Quantized PNG encoding requires 'zen-codecs' or 'c-codecs'"
                ));
            }
            #[cfg(any(
                all(feature = "c-codecs", not(feature = "forbid-c")),
                feature = "zen-codecs"
            ))]
            {
                #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                let use_c_pngquant = c
                    .enabled_codecs
                    .encoders
                    .contains(&crate::codecs::NamedEncoders::PngQuantEncoder);
                #[cfg(any(not(feature = "c-codecs"), feature = "forbid-c"))]
                let use_c_pngquant = false;

                let inner: Box<dyn Encoder> = if use_c_pngquant {
                    #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                    {
                        Box::new(
                            crate::codecs::pngquant::PngquantEncoder::create(
                                c,
                                io,
                                speed,
                                quality,
                                minimum_quality,
                                maximum_deflate,
                                None,
                            )
                            .map_err(|e| e.at(here!()))?,
                        )
                    }
                    #[cfg(any(not(feature = "c-codecs"), feature = "forbid-c"))]
                    {
                        unreachable!()
                    }
                } else {
                    #[cfg(feature = "zen-codecs")]
                    {
                        Box::new(
                            crate::codecs::zen_encoder::ZenEncoder::create_png_quantized(
                                c,
                                io,
                                speed,
                                quality,
                                minimum_quality,
                                maximum_deflate,
                                None,
                            )
                            .map_err(|e| e.at(here!()))?,
                        )
                    }
                    #[cfg(not(feature = "zen-codecs"))]
                    {
                        let _ = (speed, quality, minimum_quality, maximum_deflate);
                        return Err(nerror!(
                            ErrorKind::CodecDisabledError,
                            "The PNGQuant encoder has been disabled"
                        ));
                    }
                };
                inner
            }
        }
        s::EncoderPreset::Mozjpeg { quality, progressive, ref matte } => {
            // Prefer C mozjpeg when enabled, then Pure safe-Rust mozjpeg-rs, then zenjpeg.
            #[cfg(all(
                any(not(feature = "c-codecs"), feature = "forbid-c"),
                not(feature = "zen-codecs")
            ))]
            {
                let _ = (quality, progressive, matte);
                return Err(nerror!(
                    ErrorKind::CodecDisabledError,
                    "JPEG encoding requires 'c-codecs' or 'zen-codecs'"
                ));
            }
            #[cfg(any(
                all(feature = "c-codecs", not(feature = "forbid-c")),
                feature = "zen-codecs"
            ))]
            {
                let preference: &[crate::codecs::NamedEncoders] = &[
                    #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                    crate::codecs::NamedEncoders::MozJpegEncoder,
                    #[cfg(feature = "zen-codecs")]
                    crate::codecs::NamedEncoders::MozjpegRsEncoder,
                    #[cfg(feature = "zen-codecs")]
                    crate::codecs::NamedEncoders::ZenJpegEncoder,
                ];
                let picked = preference
                    .iter()
                    .copied()
                    .find(|e| c.enabled_codecs.encoders.contains(e))
                    .ok_or_else(|| {
                        nerror!(ErrorKind::CodecDisabledError, "No JPEG encoder is enabled")
                    })?;
                let inner: Box<dyn Encoder> = match picked {
                    #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                    crate::codecs::NamedEncoders::MozJpegEncoder => Box::new(
                        crate::codecs::mozjpeg::MozjpegEncoder::create(
                            c,
                            quality,
                            progressive,
                            matte.clone(),
                            io,
                        )
                        .map_err(|e| e.at(here!()))?,
                    ),
                    #[cfg(feature = "zen-codecs")]
                    crate::codecs::NamedEncoders::ZenJpegEncoder => Box::new(
                        crate::codecs::zen_encoder::ZenEncoder::create_jpeg(
                            c,
                            io,
                            quality,
                            progressive,
                            matte.clone(),
                            None,
                        )
                        .map_err(|e| e.at(here!()))?,
                    ),
                    #[cfg(feature = "zen-codecs")]
                    crate::codecs::NamedEncoders::MozjpegRsEncoder => Box::new(
                        crate::codecs::zen_encoder::ZenEncoder::create_mozjpeg_rs(
                            c,
                            io,
                            quality,
                            progressive,
                            matte.clone(),
                        )
                        .map_err(|e| e.at(here!()))?,
                    ),
                    _ => unreachable!("is_jpeg() matched but no branch handled {:?}", picked),
                };
                inner
            }
        }
        s::EncoderPreset::LibjpegTurbo {
            quality,
            progressive,
            optimize_huffman_coding,
            ref matte,
        } => {
            // libjpeg-turbo semantics: baseline JPEG, Annex K Huffman tables
            // (unless optimize_huffman_coding is true), no adaptive quantization.
            // c-codecs path: mozjpeg in LibJPEGv6 defaults mode. Zen fallback: zenjpeg
            // with auto_optimize(false) and optimize_huffman honoring the toggle —
            // zenjpeg is the only zen-side JPEG encoder that exposes huffman-coding
            // as a separate switch (mozjpeg-rs always optimizes).
            #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
            let preferred = crate::codecs::NamedEncoders::MozJpegEncoder;
            #[cfg(all(
                any(not(feature = "c-codecs"), feature = "forbid-c"),
                feature = "zen-codecs"
            ))]
            let preferred = crate::codecs::NamedEncoders::ZenJpegEncoder;
            #[cfg(all(
                any(not(feature = "c-codecs"), feature = "forbid-c"),
                not(feature = "zen-codecs")
            ))]
            {
                let _ = (quality, progressive, optimize_huffman_coding, matte);
                return Err(nerror!(
                    ErrorKind::CodecDisabledError,
                    "LibjpegTurbo encoder requires 'c-codecs' or 'zen-codecs'"
                ));
            }
            #[cfg(any(
                all(feature = "c-codecs", not(feature = "forbid-c")),
                feature = "zen-codecs"
            ))]
            {
                let picked =
                    c.enabled_codecs.preferred_or_first(preferred, |e| e.is_jpeg()).ok_or_else(
                        || nerror!(ErrorKind::CodecDisabledError, "No JPEG encoder is enabled"),
                    )?;
                let inner: Box<dyn Encoder> = match picked {
                    #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                    crate::codecs::NamedEncoders::MozJpegEncoder => Box::new(
                        crate::codecs::mozjpeg::MozjpegEncoder::create_classic(
                            c,
                            quality.map(|q| q as u8),
                            progressive,
                            optimize_huffman_coding,
                            matte.clone(),
                            io,
                        )
                        .map_err(|e| e.at(here!()))?,
                    ),
                    #[cfg(feature = "zen-codecs")]
                    crate::codecs::NamedEncoders::ZenJpegEncoder => Box::new(
                        crate::codecs::zen_encoder::ZenEncoder::create_jpeg_libjpeg_turbo_style(
                            c,
                            io,
                            quality,
                            progressive,
                            optimize_huffman_coding,
                            matte.clone(),
                        )
                        .map_err(|e| e.at(here!()))?,
                    ),
                    // Intentionally no MozjpegRsEncoder arm — mozjpeg-rs always
                    // optimizes Huffman tables and can't honor the disable toggle.
                    // Disable ZenJpegEncoder in enabled_codecs if you need to force
                    // the other JPEG encoder; LibjpegTurbo semantics will then fail
                    // loudly rather than silently producing optimized output.
                    _ => {
                        return Err(nerror!(
                            ErrorKind::CodecDisabledError,
                            "LibjpegTurbo preset requires MozJpeg (c-codecs) or \
                             ZenJpeg (zen-codecs) to honor its Huffman-coding \
                             toggle; got {:?}",
                            picked
                        ));
                    }
                };
                inner
            }
        }
        s::EncoderPreset::Lodepng { maximum_deflate } => {
            #[cfg(all(feature = "lodepng", not(feature = "forbid-unsafe")))]
            {
                Box::new(
                    crate::codecs::lode::LodepngEncoder::create(c, io, maximum_deflate, None)
                        .map_err(|e| e.at(here!()))?,
                )
            }
            #[cfg(all(
                any(not(feature = "lodepng"), feature = "forbid-unsafe"),
                feature = "zen-codecs"
            ))]
            {
                Box::new(
                    crate::codecs::zen_encoder::ZenEncoder::create_png_with_deflate(
                        c,
                        io,
                        maximum_deflate,
                        None,
                    )
                    .map_err(|e| e.at(here!()))?,
                )
            }
            #[cfg(all(
                any(not(feature = "lodepng"), feature = "forbid-unsafe"),
                not(feature = "zen-codecs")
            ))]
            {
                let _ = maximum_deflate;
                return Err(nerror!(
                    ErrorKind::CodecDisabledError,
                    "PNG encoding requires the 'zen-codecs' or 'lodepng' feature"
                ));
            }
        }
        s::EncoderPreset::Libpng { depth, ref matte, zlib_compression } => {
            // Prefer C libpng; fall back to any lossless PNG encoder.
            let preferred: Option<crate::codecs::NamedEncoders> = {
                #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                {
                    Some(crate::codecs::NamedEncoders::LibPngRsEncoder)
                }
                #[cfg(all(
                    any(not(feature = "c-codecs"), feature = "forbid-c"),
                    feature = "zen-codecs"
                ))]
                {
                    Some(crate::codecs::NamedEncoders::ZenPngEncoder)
                }
                #[cfg(all(
                    any(not(feature = "c-codecs"), feature = "forbid-c"),
                    not(feature = "zen-codecs"),
                    feature = "lodepng",
                    not(feature = "forbid-unsafe")
                ))]
                {
                    Some(crate::codecs::NamedEncoders::LodePngEncoder)
                }
                #[cfg(all(
                    any(not(feature = "c-codecs"), feature = "forbid-c"),
                    not(feature = "zen-codecs"),
                    any(not(feature = "lodepng"), feature = "forbid-unsafe")
                ))]
                {
                    None
                }
            };
            let is_lossless_png = |e: crate::codecs::NamedEncoders| {
                #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                let is_quant = matches!(e, crate::codecs::NamedEncoders::PngQuantEncoder);
                #[cfg(any(not(feature = "c-codecs"), feature = "forbid-c"))]
                let is_quant = false;
                e.is_png() && !is_quant
            };
            let picked = match preferred {
                Some(pref) => c.enabled_codecs.preferred_or_first(pref, is_lossless_png),
                None => c.enabled_codecs.first_encoder(is_lossless_png),
            }
            .ok_or_else(|| {
                nerror!(ErrorKind::CodecDisabledError, "No lossless PNG encoder is enabled")
            })?;
            let normalized_zlib =
                zlib_compression.and_then(|z| if z < 0 { None } else { Some(z.min(255) as u8) });
            let inner: Box<dyn Encoder> = match picked {
                #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                crate::codecs::NamedEncoders::LibPngRsEncoder => Box::new(
                    crate::codecs::libpng_encoder::LibPngEncoder::create(
                        c,
                        io,
                        depth,
                        matte.clone(),
                        normalized_zlib,
                    )
                    .map_err(|e| e.at(here!()))?,
                ),
                #[cfg(feature = "zen-codecs")]
                crate::codecs::NamedEncoders::ZenPngEncoder => Box::new(
                    crate::codecs::zen_encoder::ZenEncoder::create_png_with_options(
                        c,
                        io,
                        depth,
                        normalized_zlib,
                        None,
                        matte.clone(),
                    )
                    .map_err(|e| e.at(here!()))?,
                ),
                #[cfg(all(feature = "lodepng", not(feature = "forbid-unsafe")))]
                crate::codecs::NamedEncoders::LodePngEncoder => Box::new(
                    crate::codecs::lode::LodepngEncoder::create(c, io, None, matte.clone())
                        .map_err(|e| e.at(here!()))?,
                ),
                _ => unreachable!("is_png() matched but no branch handled {:?}", picked),
            };
            inner
        }
        s::EncoderPreset::WebPLossless => {
            #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
            let preferred = crate::codecs::NamedEncoders::WebPEncoder;
            #[cfg(all(
                any(not(feature = "c-codecs"), feature = "forbid-c"),
                feature = "zen-codecs"
            ))]
            let preferred = crate::codecs::NamedEncoders::ZenWebPEncoder;
            #[cfg(all(
                any(not(feature = "c-codecs"), feature = "forbid-c"),
                not(feature = "zen-codecs")
            ))]
            {
                return Err(nerror!(
                    ErrorKind::CodecDisabledError,
                    "WebP encoding requires 'c-codecs' or 'zen-codecs'"
                ));
            }
            #[cfg(any(
                all(feature = "c-codecs", not(feature = "forbid-c")),
                feature = "zen-codecs"
            ))]
            {
                let picked =
                    c.enabled_codecs.preferred_or_first(preferred, |e| e.is_webp()).ok_or_else(
                        || nerror!(ErrorKind::CodecDisabledError, "No WebP encoder is enabled"),
                    )?;
                let inner: Box<dyn Encoder> = match picked {
                    #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                    crate::codecs::NamedEncoders::WebPEncoder => Box::new(
                        crate::codecs::webp::WebPEncoder::create(c, io, None, Some(true), None)
                            .map_err(|e| e.at(here!()))?,
                    ),
                    #[cfg(feature = "zen-codecs")]
                    crate::codecs::NamedEncoders::ZenWebPEncoder => Box::new(
                        crate::codecs::zen_encoder::ZenEncoder::create_webp(
                            c,
                            io,
                            None,
                            Some(true),
                            None,
                            None,
                        )
                        .map_err(|e| e.at(here!()))?,
                    ),
                    _ => unreachable!("is_webp() matched but no branch handled {:?}", picked),
                };
                inner
            }
        }
        s::EncoderPreset::WebPLossy { quality } => {
            #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
            let preferred = crate::codecs::NamedEncoders::WebPEncoder;
            #[cfg(all(
                any(not(feature = "c-codecs"), feature = "forbid-c"),
                feature = "zen-codecs"
            ))]
            let preferred = crate::codecs::NamedEncoders::ZenWebPEncoder;
            #[cfg(all(
                any(not(feature = "c-codecs"), feature = "forbid-c"),
                not(feature = "zen-codecs")
            ))]
            {
                let _ = quality;
                return Err(nerror!(
                    ErrorKind::CodecDisabledError,
                    "WebP encoding requires 'c-codecs' or 'zen-codecs'"
                ));
            }
            #[cfg(any(
                all(feature = "c-codecs", not(feature = "forbid-c")),
                feature = "zen-codecs"
            ))]
            {
                let picked =
                    c.enabled_codecs.preferred_or_first(preferred, |e| e.is_webp()).ok_or_else(
                        || nerror!(ErrorKind::CodecDisabledError, "No WebP encoder is enabled"),
                    )?;
                let inner: Box<dyn Encoder> = match picked {
                    #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                    crate::codecs::NamedEncoders::WebPEncoder => Box::new(
                        crate::codecs::webp::WebPEncoder::create(
                            c,
                            io,
                            Some(quality),
                            Some(false),
                            None,
                        )
                        .map_err(|e| e.at(here!()))?,
                    ),
                    #[cfg(feature = "zen-codecs")]
                    crate::codecs::NamedEncoders::ZenWebPEncoder => Box::new(
                        crate::codecs::zen_encoder::ZenEncoder::create_webp(
                            c,
                            io,
                            Some(quality),
                            Some(false),
                            None,
                            None,
                        )
                        .map_err(|e| e.at(here!()))?,
                    ),
                    _ => unreachable!("is_webp() matched but no branch handled {:?}", picked),
                };
                inner
            }
        }
    };
    Ok(codec)
}

fn create_encoder_auto(
    ctx: &Context,
    io: IoProxy,
    bitmap_key: BitmapKey,
    decoder_io_ids: &[i32],
    details: AutoEncoderDetails,
) -> Result<Box<dyn Encoder>> {
    let mut final_format = match details.format {
        None => format_auto_select(&details).ok_or(nerror!(
            ErrorKind::InvalidArgument,
            "No formats enabled; try 'allow': {{ 'web_safe':true}}"
        ))?,
        Some(other) => other,
    };
    // Only fall back from JXL/AVIF during automatic selection; explicit
    // `Format { format: Avif | Jxl }` requests must fail with
    // `CodecDisabledError` (`reason: "format_unsupported"`) when compiled out.
    if details.format.is_none() {
        if final_format == OutputImageFormat::Jxl && !FEATURES_IMPLEMENTED.jxl {
            final_format = format_auto_select(&details).unwrap_or(OutputImageFormat::Jpeg);
        }
        if final_format == OutputImageFormat::Avif && !FEATURES_IMPLEMENTED.avif {
            final_format = format_auto_select(&details).unwrap_or(OutputImageFormat::Jpeg);
        }
    }

    let outcome: Result<Box<dyn Encoder>> = (|| {
        Ok(match final_format {
            OutputImageFormat::Keep => unreachable!(),
            OutputImageFormat::Gif => {
                #[cfg(feature = "gif")]
                {
                    Box::new(
                        crate::codecs::zen_encoder::ZenEncoder::create_gif(ctx, io, bitmap_key)
                            .map_err(|e| e.at(here!()))?,
                    )
                }
                #[cfg(not(feature = "gif"))]
                {
                    return Err(nerror!(
                        ErrorKind::CodecDisabledError,
                        "GIF encoding requires the 'gif' or 'zen-codecs' feature"
                    ));
                }
            }
            OutputImageFormat::Jpeg | OutputImageFormat::Jpg => {
                #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                {
                    create_jpeg_auto(ctx, io, bitmap_key, decoder_io_ids, details)
                        .map_err(|e| e.at(here!()))?
                }
                #[cfg(all(
                    any(not(feature = "c-codecs"), feature = "forbid-c"),
                    feature = "zen-codecs"
                ))]
                {
                    create_zen_jpeg_auto(ctx, io, details).map_err(|e| e.at(here!()))?
                }
                #[cfg(all(
                    any(not(feature = "c-codecs"), feature = "forbid-c"),
                    not(feature = "zen-codecs")
                ))]
                {
                    return Err(nerror!(
                        ErrorKind::CodecDisabledError,
                        "JPEG encoding requires 'c-codecs' or 'zen-codecs' feature"
                    ));
                }
            }
            OutputImageFormat::Png => create_png_auto(ctx, io, bitmap_key, decoder_io_ids, details)
                .map_err(|e| e.at(here!()))?,
            OutputImageFormat::Webp => {
                #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                {
                    create_webp_auto(ctx, io, bitmap_key, decoder_io_ids, details)
                        .map_err(|e| e.at(here!()))?
                }
                #[cfg(all(
                    any(not(feature = "c-codecs"), feature = "forbid-c"),
                    feature = "zen-codecs"
                ))]
                {
                    create_zen_webp_auto(ctx, io, details).map_err(|e| e.at(here!()))?
                }
                #[cfg(all(
                    any(not(feature = "c-codecs"), feature = "forbid-c"),
                    not(feature = "zen-codecs")
                ))]
                {
                    return Err(nerror!(
                        ErrorKind::CodecDisabledError,
                        "WebP encoding requires 'c-codecs' or 'zen-codecs' feature"
                    ));
                }
            }
            OutputImageFormat::Jxl => {
                #[cfg(feature = "zen-codecs")]
                {
                    let generic_quality =
                        details.quality_profile.map(|qp| zencodec_generic_quality(&qp));
                    let lossless = details.needs_lossless.unwrap_or(false);
                    Box::new(
                        crate::codecs::zen_encoder::ZenEncoder::create_jxl(
                            ctx,
                            io,
                            None,
                            lossless,
                            generic_quality,
                        )
                        .map_err(|e| e.at(here!()))?,
                    )
                }
                #[cfg(not(feature = "zen-codecs"))]
                {
                    return Err(nerror!(
                        ErrorKind::CodecDisabledError,
                        "JXL encoding requires 'zen-codecs' feature"
                    ));
                }
            }
            OutputImageFormat::Avif => {
                #[cfg(feature = "zen-codecs")]
                {
                    // quality_profile drives zencodec's generic-quality knob with the
                    // profile's libjpeg-turbo-scale quality (zenavif calibrates that to
                    // a native AVIF quality internally) rather than the raw per-codec
                    // avif column.
                    let quality = details.quality_profile.map(|qp| zencodec_generic_quality(&qp));
                    let speed = details.quality_profile.map(|qp| get_quality_hints(&qp).avif_s);
                    let lossless = details.needs_lossless.unwrap_or(false);
                    Box::new(
                        crate::codecs::zen_encoder::ZenEncoder::create_avif(
                            ctx,
                            io,
                            quality,
                            speed,
                            lossless,
                            details.matte.clone(),
                        )
                        .map_err(|e| e.at(here!()))?,
                    )
                }
                #[cfg(not(feature = "zen-codecs"))]
                {
                    return Err(nerror!(
                        ErrorKind::CodecDisabledError,
                        "AVIF encoding requires 'zen-codecs' feature"
                    ));
                }
            }
        })
    })();
    outcome.map_err(|err| {
        crate::codecs::capabilities::enrich_encode_denied_for_format(ctx, final_format, err)
    })
    //libpng depth is 32 if alpha, 24 otherwise, zlib=9 if png_max_deflate=true, otherwise none
    //pngquant quality is 100 if png_quality is none
    //pngquant minimum_quality defaults to zero
    //jpeg quality default is 90.
    // libjpegturbo optimize_huffman_coding defaults to jpeg_progressive
    // webplossy quality defaults to 80
}

// Static table of values for each quality profile
#[derive(Debug, Clone, Copy)]
struct QualityProfileHints {
    profile: Option<QualityProfile>,
    p: f32,
    ssim2: f32,
    // butteraugli: Option<u8>,
    moz: f32,
    jpegli: f32,
    webp: f32,
    webp_m: u8,
    avif: f32,
    avif_s: u8,
    jxl: f32,
    jxl_e: u8,
    png: u8,
    png_max: u8,
    png_s: u8,
}
const ABSOLUTE_LOWEST_HINTS: QualityProfileHints = QualityProfileHints {
    profile: Some(QualityProfile::Percent(0.0)),
    p: 0.0,
    ssim2: 0.0,
    moz: 0.0,
    jpegli: 0.0,
    webp: 0.0,
    webp_m: 5,
    avif: 0.0,
    avif_s: 6,
    jxl: 25.0,
    jxl_e: 6,
    png: 0,
    png_max: 4,
    png_s: 4,
};
#[rustfmt::skip]
const QUALITY_HINTS: [QualityProfileHints; 8] = [
    QualityProfileHints { profile: Some(QualityProfile::Lowest),
        p: 15.0, ssim2: 10.0, moz: 15.0, jpegli: 15.0, webp: 15.0, webp_m: 6, avif: 23.0, avif_s: 6, jxl: 13.0, jxl_e: 5, png: 0, png_max: 10, png_s: 4 },
    QualityProfileHints { profile: Some(QualityProfile::Low),
        p: 20.0, ssim2: 30.0, moz: 20.0, jpegli: 20.0, webp: 20.0, webp_m: 6, avif: 34.0, avif_s: 6, jxl: 7.4, jxl_e: 6, png: 0, png_max: 20, png_s: 4 },
    QualityProfileHints { profile: Some(QualityProfile::MediumLow),
        p: 34.0, ssim2: 50.0, moz: 34.0, jpegli: 34.0, webp: 34.0, webp_m: 6, avif: 45.0, avif_s: 6, jxl: 4.3, jxl_e: 5, png: 0, png_max: 35, png_s: 4 },
    QualityProfileHints { profile: Some(QualityProfile::Medium),
        p: 55.0, ssim2: 60.0, moz: 57.0, jpegli: 52.0, webp: 53.0, webp_m: 5, avif: 44.0, avif_s: 6, jxl: 3.92, jxl_e: 5, png: 0, png_max: 55, png_s: 4 },
    QualityProfileHints { profile: Some(QualityProfile::Good),
        p: 73.0, ssim2: 70.0, moz: 73.0, jpegli: 73.0, webp: 76.0, webp_m: 6, avif: 55.0, avif_s: 6, jxl: 2.58, jxl_e: 5, png: 50, png_max: 100, png_s: 4 },
    QualityProfileHints { profile: Some(QualityProfile::High),
        p: 91.0, ssim2: 85.0, moz: 91.0, jpegli: 91.0, webp: 93.0, webp_m: 5, avif: 66.0, avif_s: 6, jxl: 1.0, jxl_e: 5, png: 80, png_max: 100, png_s: 4 },
    QualityProfileHints { profile: Some(QualityProfile::Highest),
        p: 96.0, ssim2: 90.0, moz: 96.0, jpegli: 96.0, webp: 96.0, webp_m: 5, avif: 100.0, avif_s: 6, jxl: 0.5, jxl_e: 0, png: 90, png_max: 100, png_s: 4 },
    QualityProfileHints { profile: Some(QualityProfile::Lossless),
        p: 100.0, ssim2: 100.0, moz: 100.0, jpegli: 100.0, webp: 100.0, webp_m: 6, avif: 100.0, avif_s: 5, jxl: 0.0, jxl_e: 6, png: 100, png_max: 100, png_s: 4 }
];

fn approximate_quality_profile(qp: Option<QualityProfile>) -> f32 {
    match qp {
        Some(find) => get_quality_hints(&find).p,
        None => 90.0,
    }
}

/// **Measured** libjpeg-turbo quality (0–100, the unit imageflow's `quality_profile`
/// is expressed in) → SSIMULACRA2. Median over an 81,552-cell sweep — codec-corpus
/// 502 images (CID22/clic2025/gb82/gb82-sc/imazen-26) × {64,256,1024,native≤4MP} × 24
/// quality values × 2 encoders, scored with fast-ssim2, 2026-06-26 (see
/// `benchmarks/jpeg-q-ssim2-2026-06-26/`). Replaces the prior hand-guessed anchors.
/// Canonical copy: `zencodecs::quality_calibration::LIBJPEG_TURBO` (duplicated here
/// because imageflow doesn't depend on zencodecs — keep in sync).
///
/// Accuracy: central estimate. SSIMULACRA2 at a fixed quality has ~±7 IQR content
/// spread (wider at the tails). This table feeds ONLY the zenjpeg `ApproxSsim2`
/// path (native JPEG), which consumes it as an ssim2 target; the WebP/JXL/AVIF
/// generic-quality knob takes the libjpeg-turbo dial itself (see
/// [`zencodec_generic_quality`] — passing the ssim2 score there was the
/// double-mapping bug fixed 2026-07-19).
#[cfg(feature = "zen-codecs")]
#[rustfmt::skip]
const LIBJPEG_TURBO_Q_TO_SSIM2: [(f32, f32); 24] = [
    (5.0, -26.4), (10.0, 10.5), (15.0, 28.6), (20.0, 39.2), (25.0, 46.1), (30.0, 51.1),
    (35.0, 55.4), (40.0, 58.1), (45.0, 60.7), (50.0, 62.9), (55.0, 64.7), (60.0, 66.4),
    (65.0, 68.6), (70.0, 70.9), (75.0, 73.4), (80.0, 76.1), (85.0, 79.1), (88.0, 81.0),
    (90.0, 82.5), (92.0, 83.9), (94.0, 85.5), (96.0, 86.9), (98.0, 87.8), (100.0, 88.4),
];

/// **Measured** mozjpeg+evalchroma (imageflow-2's actual JPEG encoder) quality →
/// SSIMULACRA2, same sweep. mozjpeg tracks ~1–2 ssim2 below libjpeg-turbo through q95
/// but reaches a higher q100 ceiling (91.9 vs 88.4) via evalchroma's content-adaptive
/// 4:4:4, and is 15–30% more byte-efficient (largest edge at low bitrate). This is the
/// faithful q→ssim2 for what imageflow's JPEG path actually emits; provided for a future
/// JPEG-specific calibration (the live path currently uses the libjpeg-turbo reference
/// dial above). Canonical copy: `zencodecs::quality_calibration::MOZJPEG_EVALCHROMA`.
#[cfg(feature = "zen-codecs")]
#[rustfmt::skip]
#[allow(dead_code)]
const MOZJPEG_EVALCHROMA_Q_TO_SSIM2: [(f32, f32); 24] = [
    (5.0, -37.3), (10.0, 2.0), (15.0, 22.0), (20.0, 32.9), (25.0, 41.3), (30.0, 46.8),
    (35.0, 51.4), (40.0, 54.9), (45.0, 57.4), (50.0, 60.2), (55.0, 62.4), (60.0, 64.3),
    (65.0, 67.0), (70.0, 69.2), (75.0, 72.3), (80.0, 75.1), (85.0, 78.0), (88.0, 80.1),
    (90.0, 81.8), (92.0, 83.3), (94.0, 85.2), (96.0, 87.4), (98.0, 89.7), (100.0, 91.9),
];

/// Map a libjpeg-turbo quality (0–100) to an approximate SSIMULACRA2 score via
/// piecewise-linear interpolation over [`LIBJPEG_TURBO_Q_TO_SSIM2`].
#[cfg(feature = "zen-codecs")]
fn libjpeg_turbo_quality_to_ssim2(q: f32) -> f32 {
    let q = q.clamp(0.0, 100.0);
    let table = &LIBJPEG_TURBO_Q_TO_SSIM2;
    if q <= table[0].0 {
        return table[0].1;
    }
    for pair in table.windows(2) {
        let (q0, s0) = pair[0];
        let (q1, s1) = pair[1];
        if q <= q1 {
            let t = (q - q0) / (q1 - q0);
            return s0 + t * (s1 - s0);
        }
    }
    table[table.len() - 1].1
}

/// SSIMULACRA2-unit generic quality for a `quality_profile`: resolves the
/// profile to its libjpeg-turbo quality, then maps it through
/// [`LIBJPEG_TURBO_Q_TO_SSIM2`]. Consumed ONLY by the zen JPEG path, whose
/// `zenjpeg::Quality::ApproxSsim2` genuinely takes SSIMULACRA2 units.
#[cfg(feature = "zen-codecs")]
fn generic_quality_ssim2(qp: &QualityProfile) -> f32 {
    libjpeg_turbo_quality_to_ssim2(approximate_quality_profile(Some(*qp)))
}

/// Generic-quality value for zencodec's `with_generic_quality` knob
/// (WebP/JXL/AVIF): the profile's libjpeg-turbo-scale quality (`p`).
///
/// zencodec defines the knob as a calibrated 0–100 scale, and each zen codec
/// re-maps it through its OWN measured libjpeg-q→native table (zenwebp
/// `calibrated_webp_quality`, zenavif `calibrated_avif_quality`, jxl-encoder
/// `calibrated_jxl_quality` — all documented "Map generic quality
/// (libjpeg-turbo scale) to … native quality"). Feeding the ssim2 SCORE of
/// that quality instead double-maps through mismatched units (deflated
/// high-q, inflated low-q). See [`generic_quality_ssim2`] for the one path
/// (zen JPEG `ApproxSsim2`) that really wants ssim2 units.
#[cfg(feature = "zen-codecs")]
fn zencodec_generic_quality(qp: &QualityProfile) -> f32 {
    approximate_quality_profile(Some(*qp))
}

#[inline]
fn interpolate_value(ratio: f32, a: f32, b: f32) -> f32 {
    let ratio = ratio.clamp(0.0, 1.0);
    a + ratio * (b - a)
}
fn get_quality_hints_with_dpr(qp: &QualityProfile, dpr: Option<f32>) -> QualityProfileHints {
    let hints = get_quality_hints(qp);
    if dpr.is_none() || dpr.unwrap() == 3.0 {
        return hints;
    }
    // DO NOT DELETE THIS COMMENT
    // Browsers try to keep CSS pixels per device inch at 150dp.
    // This usually means a 3x dppx value for most phones and many laptops, 2x or 1.x for lower-end laptop/desktop screens.
    // We adjust the quality perceptually on the assumption that a dpr of 1 is client-side upscaled 3x from the native resolution.
    // And vice versa for 9x (3x downscaled)
    // The qp-dpr value provided by the HTML represents the fixed ratio of image to CSS pixels the author is assuming.
    // Example: <img src="i.jpg?w=800&qp=good&qp-dpr=2" width="400" >
    // We want to increase quality when dpr < 3, and decrease it when dpr > 3.

    let quality_factor = 3.0 / dpr.unwrap().clamp(0.1, 12.0);
    // We'll use the ssim2 value to adjust the quality factor.
    // We can go with a quality value that is half the ssim2 value if the dpi is double
    // No sense going below 10.0 or above 90.0
    let target_ssim2 = (hints.ssim2 * quality_factor).clamp(10.0, 90.0);

    get_quality_hints_by_ssim2(target_ssim2)
}
fn get_quality_hints(qp: &QualityProfile) -> QualityProfileHints {
    match qp {
        QualityProfile::Percent(v) => {
            let percent = v.clamp(0.0, 100.0);
            // find next highest value
            let higher = QUALITY_HINTS.iter().find(|q| q.p >= percent).unwrap();
            if higher.p == percent {
                return *higher;
            }
            let lower = QUALITY_HINTS
                .iter()
                .rev()
                .find(|q| q.p < percent)
                .unwrap_or(&ABSOLUTE_LOWEST_HINTS);
            if lower.p >= higher.p || percent < lower.p || percent > higher.p {
                panic!("Invalid interpolation values");
            }
            let interpolation_ratio = (percent - lower.p) / (higher.p - lower.p);
            QualityProfileHints {
                profile: Some(QualityProfile::Percent(percent)),
                p: percent,
                ssim2: interpolate_value(interpolation_ratio, lower.ssim2, higher.ssim2),
                moz: interpolate_value(interpolation_ratio, lower.moz, higher.moz),
                jpegli: interpolate_value(interpolation_ratio, lower.jpegli, higher.jpegli),
                webp: interpolate_value(interpolation_ratio, lower.webp, higher.webp),
                avif: interpolate_value(interpolation_ratio, lower.avif, higher.avif),
                jxl: interpolate_value(interpolation_ratio, lower.jxl, higher.jxl),
                png: interpolate_value(interpolation_ratio, lower.png as f32, higher.png as f32)
                    .clamp(0.0, 100.0) as u8,
                png_max: interpolate_value(
                    interpolation_ratio,
                    lower.png_max as f32,
                    higher.png_max as f32,
                )
                .clamp(0.0, 100.0) as u8,
                png_s: higher.png_s,
                jxl_e: higher.jxl_e,
                webp_m: higher.webp_m,
                avif_s: higher.avif_s,
            }
        }
        qp => {
            *QUALITY_HINTS.iter().find(|q| q.profile == Some(*qp)).expect("Missing quality profile")
        }
    }
}

fn get_quality_hints_by_ssim2(ssim2: f32) -> QualityProfileHints {
    let target = ssim2.clamp(0.0, 100.0);
    // find next highest value
    let higher = QUALITY_HINTS.iter().find(|q| q.ssim2 >= target).unwrap();
    if higher.ssim2 == target {
        return *higher;
    }
    let lower =
        QUALITY_HINTS.iter().rev().find(|q| q.ssim2 < target).unwrap_or(&ABSOLUTE_LOWEST_HINTS);
    if lower.ssim2 >= higher.ssim2 || target < lower.ssim2 || target > higher.ssim2 {
        panic!("Invalid interpolation values");
    }
    let interpolation_ratio = (target - lower.ssim2) / (higher.ssim2 - lower.ssim2);
    let p = interpolate_value(interpolation_ratio, lower.p, higher.p);
    QualityProfileHints {
        profile: Some(QualityProfile::Percent(p)),
        p,
        ssim2: interpolate_value(interpolation_ratio, lower.ssim2, higher.ssim2),
        moz: interpolate_value(interpolation_ratio, lower.moz, higher.moz),
        jpegli: interpolate_value(interpolation_ratio, lower.jpegli, higher.jpegli),
        webp: interpolate_value(interpolation_ratio, lower.webp, higher.webp),
        avif: interpolate_value(interpolation_ratio, lower.avif, higher.avif),
        jxl: interpolate_value(interpolation_ratio, lower.jxl, higher.jxl),
        png: interpolate_value(interpolation_ratio, lower.png as f32, higher.png as f32)
            .clamp(0.0, 100.0) as u8,
        png_max: interpolate_value(interpolation_ratio, lower.png_max as f32, higher.png_max as f32)
            .clamp(0.0, 100.0) as u8,
        png_s: higher.png_s,
        jxl_e: higher.jxl_e,
        webp_m: higher.webp_m,
        avif_s: higher.avif_s,
    }
}

#[cfg(feature = "zen-codecs")]
fn create_zen_jpeg_auto(
    ctx: &Context,
    io: IoProxy,
    details: AutoEncoderDetails,
) -> Result<Box<dyn Encoder>> {
    // Mirror create_jpeg_auto: honor encoder_hints.jpeg.{quality,progressive,mimic},
    // quality_profile, and details.matte.
    // Default/Mozjpeg style routes to pure safe-Rust `mozjpeg-rs` for mozjpeg
    // parity; `Jpegli` routes to `zenjpeg`; `LibjpegTurbo` routes to `zenjpeg`
    // in classic Annex K mode.
    let profile_hints = details
        .quality_profile
        .map(|qp| get_quality_hints_with_dpr(&qp, details.quality_profile_dpr));
    let manual_and_default_hints = details.encoder_hints.and_then(|hints| hints.jpeg);
    let manual_quality = manual_and_default_hints.and_then(|hints| hints.quality);
    let mut progressive =
        manual_and_default_hints.and_then(|hints| hints.progressive).unwrap_or(true);
    if details.allow.jpeg_progressive != Some(true) {
        progressive = false;
    }
    let style =
        manual_and_default_hints.and_then(|hints| hints.mimic).unwrap_or(JpegEncoderStyle::Default);

    match style {
        JpegEncoderStyle::Jpegli => {
            let (native_quality, generic_quality) = match manual_quality {
                Some(q) => (Some(q.clamp(0.0, 100.0) as u8), None),
                None => match details.quality_profile {
                    Some(qp) => (None, Some(generic_quality_ssim2(&qp))),
                    None => (Some(90), None),
                },
            };
            Ok(Box::new(
                crate::codecs::zen_encoder::ZenEncoder::create_jpeg(
                    ctx,
                    io,
                    native_quality,
                    Some(progressive),
                    details.matte.clone(),
                    generic_quality,
                )
                .map_err(|e| e.at(here!()))?,
            ))
        }
        JpegEncoderStyle::LibjpegTurbo => {
            let q = profile_hints
                .map(|hints| hints.moz)
                .or(manual_quality)
                .unwrap_or(90.0)
                .clamp(0.0, 100.0) as i32;
            Ok(Box::new(
                crate::codecs::zen_encoder::ZenEncoder::create_jpeg_libjpeg_turbo_style(
                    ctx,
                    io,
                    Some(q),
                    Some(progressive),
                    Some(progressive),
                    details.matte.clone(),
                )
                .map_err(|e| e.at(here!()))?,
            ))
        }
        JpegEncoderStyle::Default => {
            let use_mozjpeg_rs = ctx
                .enabled_codecs
                .encoders
                .contains(&crate::codecs::NamedEncoders::MozjpegRsEncoder);
            if use_mozjpeg_rs {
                let moz_quality = profile_hints
                    .map(|hints| hints.moz)
                    .or(manual_quality)
                    .unwrap_or(90.0)
                    .clamp(0.0, 100.0) as u8;
                Ok(Box::new(
                    crate::codecs::zen_encoder::ZenEncoder::create_mozjpeg_rs(
                        ctx,
                        io,
                        Some(moz_quality),
                        Some(progressive),
                        details.matte.clone(),
                    )
                    .map_err(|e| e.at(here!()))?,
                ))
            } else {
                // Fall back to `zenjpeg` when `mozjpeg-rs` is denied so
                // `Format { format: Jpeg }` matches `v1/capabilities`
                // reporting `jpeg.can_encode == true`.
                let (native_quality, generic_quality) = match manual_quality {
                    Some(q) => (Some(q.clamp(0.0, 100.0) as u8), None),
                    None => match details.quality_profile {
                        Some(qp) => (None, Some(generic_quality_ssim2(&qp))),
                        None => (Some(90), None),
                    },
                };
                Ok(Box::new(
                    crate::codecs::zen_encoder::ZenEncoder::create_jpeg(
                        ctx,
                        io,
                        native_quality,
                        Some(progressive),
                        details.matte.clone(),
                        generic_quality,
                    )
                    .map_err(|e| e.at(here!()))?,
                ))
            }
        }
        JpegEncoderStyle::Mozjpeg => {
            let moz_quality = profile_hints
                .map(|hints| hints.moz)
                .or(manual_quality)
                .unwrap_or(90.0)
                .clamp(0.0, 100.0) as u8;
            Ok(Box::new(
                crate::codecs::zen_encoder::ZenEncoder::create_mozjpeg_rs(
                    ctx,
                    io,
                    Some(moz_quality),
                    Some(progressive),
                    details.matte.clone(),
                )
                .map_err(|e| e.at(here!()))?,
            ))
        }
    }
}

#[cfg(feature = "zen-codecs")]
fn create_zen_webp_auto(
    ctx: &Context,
    io: IoProxy,
    details: AutoEncoderDetails,
) -> Result<Box<dyn Encoder>> {
    // Resolve lossless from BOTH the format-level `needs_lossless` AND
    // the per-format `encoder_hints.webp.lossless`. Mirrors create_webp_auto
    // (the c-codecs path) so `&webp.lossless=true` works on zen-only too.
    let manual_and_default_hints = details.encoder_hints.and_then(|hints| hints.webp);
    let manual_lossless = match manual_and_default_hints.and_then(|hints| hints.lossless) {
        Some(s::BoolKeep::Keep) => {
            Some(details.source_image_info.map(|info| info.lossless).unwrap_or(false))
        }
        Some(s::BoolKeep::True) => Some(true),
        Some(s::BoolKeep::False) => Some(false),
        None => None,
    };
    let lossless = details.needs_lossless.or(manual_lossless).unwrap_or(false);
    let profile_hints = details
        .quality_profile
        .map(|qp| get_quality_hints_with_dpr(&qp, details.quality_profile_dpr));
    let manual_quality = manual_and_default_hints.and_then(|hints| hints.quality);
    let (native_quality, generic_quality) = if lossless {
        (Some(80.0), None)
    } else if let Some(q) = manual_quality {
        (Some(q.clamp(0.0, 100.0)), None)
    } else if let Some(hints) = profile_hints {
        (None, Some(hints.p))
    } else {
        (Some(80.0), None)
    };
    Ok(Box::new(
        crate::codecs::zen_encoder::ZenEncoder::create_webp(
            ctx,
            io,
            native_quality,
            Some(lossless),
            details.matte.clone(),
            generic_quality,
        )
        .map_err(|e| e.at(here!()))?,
    ))
}

#[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
fn create_jpeg_auto(
    ctx: &Context,
    io: IoProxy,
    bitmap_key: BitmapKey,
    decoder_io_ids: &[i32],
    details: AutoEncoderDetails,
) -> Result<Box<dyn Encoder>> {
    // When both `c-codecs` and `zen-codecs` are compiled and C `mozjpeg` is
    // denied, fall back to enabled zen JPEG encoders so `Format { format: Jpeg }`
    // matches `v1/context/capabilities` reporting `jpeg.can_encode == true`.
    #[cfg(feature = "zen-codecs")]
    if !ctx.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::MozJpegEncoder) {
        return create_zen_jpeg_auto(ctx, io, details);
    }

    let profile_hints = details
        .quality_profile
        .map(|qp| get_quality_hints_with_dpr(&qp, details.quality_profile_dpr));

    let manual_and_default_hints = details.encoder_hints.and_then(|hints| hints.jpeg);

    let mut progressive =
        manual_and_default_hints.and_then(|hints| hints.progressive).unwrap_or(true);
    if details.allow.jpeg_progressive != Some(true) {
        progressive = false;
    }

    let manual_quality = manual_and_default_hints.and_then(|hints| hints.quality);

    let matte = details.matte;
    let moz_quality = profile_hints
        .map(|hints: QualityProfileHints| hints.moz)
        .or(manual_quality)
        .unwrap_or(90.0)
        .clamp(0.0, 100.0) as u8;

    let _jpegli_quality = profile_hints
        .map(|hints: QualityProfileHints| hints.jpegli)
        .or(manual_quality)
        .unwrap_or(90.0)
        .clamp(0.0, 100.0) as u8;

    //TODO: technically we should ignore the manual hint if qp is specified.
    //Once we have tuned the quality profile, we should use that regardless.
    let style =
        manual_and_default_hints.and_then(|hints| hints.mimic).unwrap_or(JpegEncoderStyle::Default);

    match style {
        JpegEncoderStyle::LibjpegTurbo => {
            let optimize_coding = progressive;
            Ok(Box::new(
                crate::codecs::mozjpeg::MozjpegEncoder::create_classic(
                    ctx,
                    Some(moz_quality),
                    Some(progressive),
                    Some(optimize_coding),
                    matte,
                    io,
                )
                .map_err(|e| e.at(here!()))?,
            ))
        }
        JpegEncoderStyle::Default | JpegEncoderStyle::Mozjpeg | JpegEncoderStyle::Jpegli => {
            //TODO: expand when we get jpegli
            Ok(Box::new(
                crate::codecs::mozjpeg::MozjpegEncoder::create(
                    ctx,
                    Some(moz_quality),
                    Some(progressive),
                    matte,
                    io,
                )
                .map_err(|e| e.at(here!()))?,
            ))
        }
    }
}
#[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
fn create_webp_auto(
    ctx: &Context,
    io: IoProxy,
    bitmap_key: BitmapKey,
    decoder_io_ids: &[i32],
    details: AutoEncoderDetails,
) -> Result<Box<dyn Encoder>> {
    // When both `c-codecs` and `zen-codecs` are compiled and C `libwebp` is
    // denied, fall back to enabled `zenwebp` so `Format { format: Webp }`
    // matches `v1/context/capabilities` reporting `webp.can_encode == true`.
    #[cfg(feature = "zen-codecs")]
    if !ctx.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::WebPEncoder) {
        return create_zen_webp_auto(ctx, io, details);
    }

    let profile_hints = details
        .quality_profile
        .map(|qp| get_quality_hints_with_dpr(&qp, details.quality_profile_dpr));
    let manual_and_default_hints = details.encoder_hints.and_then(|hints| hints.webp);
    let manual_quality = manual_and_default_hints.and_then(|hints| hints.quality);
    let manual_lossless = match manual_and_default_hints.and_then(|hints| hints.lossless) {
        Some(BoolKeep::Keep) => {
            Some(details.source_image_info.map(|info| info.lossless).unwrap_or(false))
        }
        Some(BoolKeep::True) => Some(true),
        Some(BoolKeep::False) => Some(false),
        None => None,
    };
    let matte = details.matte;
    let manual_quality =
        manual_and_default_hints.and_then(|hints| hints.quality).unwrap_or(80.0).clamp(0.0, 100.0);

    // If there is no lossless=keep, webp.lossless=keep + lossless format (nor any lossless=true), go lossy
    let lossless = details.needs_lossless.or(manual_lossless).unwrap_or(false);
    let quality = if !lossless {
        Some(profile_hints.map(|hints| hints.webp).unwrap_or(manual_quality))
    } else {
        None
    };

    Ok(Box::new(
        crate::codecs::webp::WebPEncoder::create(ctx, io, quality, Some(lossless), matte)
            .map_err(|e| e.at(here!()))?,
    ))
}

fn create_lossless_png_auto(
    ctx: &Context,
    io: IoProxy,
    preferred: Option<crate::codecs::NamedEncoders>,
    max_deflate: Option<bool>,
    matte: Option<s::Color>,
    needs_alpha: bool,
) -> Result<Box<dyn Encoder>> {
    let is_lossless_png = |e: crate::codecs::NamedEncoders| {
        #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
        let is_quant = matches!(e, crate::codecs::NamedEncoders::PngQuantEncoder);
        #[cfg(any(not(feature = "c-codecs"), feature = "forbid-c"))]
        let is_quant = false;
        e.is_png() && !is_quant
    };
    let picked = match preferred {
        Some(pref) => ctx.enabled_codecs.preferred_or_first(pref, is_lossless_png),
        None => ctx.enabled_codecs.first_encoder(is_lossless_png),
    }
    .ok_or_else(|| nerror!(ErrorKind::CodecDisabledError, "No lossless PNG encoder is enabled"))?;
    match picked {
        #[cfg(feature = "zen-codecs")]
        crate::codecs::NamedEncoders::ZenPngEncoder => Ok(Box::new(
            crate::codecs::zen_encoder::ZenEncoder::create_png_with_deflate(
                ctx,
                io,
                max_deflate,
                matte,
            )
            .map_err(|e| e.at(here!()))?,
        )),
        #[cfg(all(feature = "lodepng", not(feature = "forbid-unsafe")))]
        crate::codecs::NamedEncoders::LodePngEncoder => Ok(Box::new(
            crate::codecs::lode::LodepngEncoder::create(ctx, io, max_deflate, matte)
                .map_err(|e| e.at(here!()))?,
        )),
        #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
        crate::codecs::NamedEncoders::LibPngRsEncoder => {
            let depth = if !needs_alpha { s::PngBitDepth::Png24 } else { s::PngBitDepth::Png32 };
            let zlib_compression = if max_deflate == Some(true) { Some(9) } else { None };
            Ok(Box::new(
                crate::codecs::libpng_encoder::LibPngEncoder::create(
                    ctx,
                    io,
                    Some(depth),
                    matte,
                    zlib_compression,
                )
                .map_err(|e| e.at(here!()))?,
            ))
        }
        _ => unreachable!("is_png() && !is_quant matched unhandled encoder {:?}", picked),
    }
}

fn create_quantized_png_auto(
    ctx: &Context,
    io: IoProxy,
    speed: Option<u8>,
    quality: Option<u8>,
    minimum_quality: Option<u8>,
    max_deflate: Option<bool>,
    matte: Option<s::Color>,
) -> Result<Box<dyn Encoder>> {
    #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
    {
        if ctx.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::PngQuantEncoder)
            && ctx.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::LodePngEncoder)
        {
            return Ok(Box::new(
                crate::codecs::pngquant::PngquantEncoder::create(
                    ctx,
                    io,
                    speed,
                    quality,
                    minimum_quality,
                    max_deflate,
                    matte,
                )
                .map_err(|e| e.at(here!()))?,
            ));
        }
        #[cfg(feature = "zen-codecs")]
        if ctx.enabled_codecs.encoders.contains(&crate::codecs::NamedEncoders::ZenPngEncoder) {
            return Ok(Box::new(
                crate::codecs::zen_encoder::ZenEncoder::create_png_quantized(
                    ctx,
                    io,
                    speed,
                    quality,
                    minimum_quality,
                    max_deflate,
                    matte,
                )
                .map_err(|e| e.at(here!()))?,
            ));
        }
        Err(nerror!(ErrorKind::CodecDisabledError, "No quantized PNG encoder is enabled"))
    }
    #[cfg(all(any(not(feature = "c-codecs"), feature = "forbid-c"), feature = "zen-codecs"))]
    {
        Ok(Box::new(
            crate::codecs::zen_encoder::ZenEncoder::create_png_quantized(
                ctx,
                io,
                speed,
                quality,
                minimum_quality,
                max_deflate,
                matte,
            )
            .map_err(|e| e.at(here!()))?,
        ))
    }
    #[cfg(all(any(not(feature = "c-codecs"), feature = "forbid-c"), not(feature = "zen-codecs")))]
    {
        let _ = (ctx, io, speed, quality, minimum_quality, max_deflate, matte);
        Err(nerror!(
            ErrorKind::CodecDisabledError,
            "Quantized PNG encoding requires 'zen-codecs' or 'c-codecs'"
        ))
    }
}

fn create_png_auto(
    ctx: &Context,
    io: IoProxy,
    bitmap_key: BitmapKey,
    decoder_io_ids: &[i32],
    details: AutoEncoderDetails,
) -> Result<Box<dyn Encoder>> {
    let profile_hints = details
        .quality_profile
        .map(|qp| get_quality_hints_with_dpr(&qp, details.quality_profile_dpr));
    let manual_and_default_hints = details.encoder_hints.and_then(|hints| hints.png);
    let manual_quality = manual_and_default_hints.and_then(|hints| hints.quality);
    let matte = details.matte;
    let png_style =
        manual_and_default_hints.and_then(|hints| hints.mimic).unwrap_or(PngEncoderStyle::Default);
    let manual_lossless = manual_and_default_hints.and_then(|hints| hints.lossless);
    //TODO: Note that PNG has special rules for the default value of lossless - the manual hint wins
    let lossless = match (details.needs_lossless, manual_lossless) {
        (Some(true), _) => Some(true),
        (_, Some(BoolKeep::Keep)) => {
            Some(details.source_image_info.map(|info| info.lossless).unwrap_or(false))
        }
        (_, Some(BoolKeep::True)) => Some(true),
        (_, Some(BoolKeep::False)) => Some(false),
        (Some(false), None) => Some(false),
        (None, None) => Some(manual_quality.is_none() || png_style == PngEncoderStyle::Libpng),
    }
    .unwrap();

    let max_deflate = manual_and_default_hints.and_then(|hints| hints.hint_max_deflate);

    let default_lossless_preferred: Option<crate::codecs::NamedEncoders> = {
        #[cfg(all(any(not(feature = "c-codecs"), feature = "forbid-c"), feature = "zen-codecs"))]
        {
            Some(crate::codecs::NamedEncoders::ZenPngEncoder)
        }
        #[cfg(all(
            not(all(
                any(not(feature = "c-codecs"), feature = "forbid-c"),
                feature = "zen-codecs"
            )),
            feature = "lodepng",
            not(feature = "forbid-unsafe")
        ))]
        {
            Some(crate::codecs::NamedEncoders::LodePngEncoder)
        }
        #[cfg(all(
            not(all(
                any(not(feature = "c-codecs"), feature = "forbid-c"),
                feature = "zen-codecs"
            )),
            any(not(feature = "lodepng"), feature = "forbid-unsafe")
        ))]
        {
            None
        }
    };

    if let Some(profile_hints) = profile_hints {
        if profile_hints.png == 100 || lossless {
            create_lossless_png_auto(
                ctx,
                io,
                default_lossless_preferred,
                max_deflate,
                matte,
                details.needs_alpha,
            )
        } else {
            create_quantized_png_auto(
                ctx,
                io,
                Some(profile_hints.png_s),
                Some(profile_hints.png_max),
                Some(profile_hints.png),
                max_deflate,
                matte,
            )
        }
    } else {
        match png_style {
            PngEncoderStyle::Libpng => {
                let preferred: Option<crate::codecs::NamedEncoders> = {
                    #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
                    {
                        Some(crate::codecs::NamedEncoders::LibPngRsEncoder)
                    }
                    #[cfg(all(
                        any(not(feature = "c-codecs"), feature = "forbid-c"),
                        feature = "zen-codecs"
                    ))]
                    {
                        Some(crate::codecs::NamedEncoders::ZenPngEncoder)
                    }
                    #[cfg(all(
                        any(not(feature = "c-codecs"), feature = "forbid-c"),
                        not(feature = "zen-codecs"),
                        feature = "lodepng",
                        not(feature = "forbid-unsafe")
                    ))]
                    {
                        Some(crate::codecs::NamedEncoders::LodePngEncoder)
                    }
                    #[cfg(all(
                        any(not(feature = "c-codecs"), feature = "forbid-c"),
                        not(feature = "zen-codecs"),
                        any(not(feature = "lodepng"), feature = "forbid-unsafe")
                    ))]
                    {
                        None
                    }
                };

                create_lossless_png_auto(
                    ctx,
                    io,
                    preferred,
                    max_deflate,
                    matte,
                    details.needs_alpha,
                )
            }
            PngEncoderStyle::Pngquant | PngEncoderStyle::Default if !lossless => {
                let manual_quality = manual_quality.map(|s| s.clamp(0.0, 100.0) as u8);
                let manual_min_quality = manual_and_default_hints
                    .and_then(|hints| hints.min_quality)
                    .map(|s| s.clamp(0.0, 100.0) as u8);
                let manual_quantization_speed = manual_and_default_hints
                    .and_then(|hints| hints.quantization_speed)
                    .map(|s| s.clamp(1, 10));
                create_quantized_png_auto(
                    ctx,
                    io,
                    manual_quantization_speed,
                    manual_quality,
                    manual_min_quality,
                    max_deflate,
                    matte,
                )
            }
            PngEncoderStyle::Lodepng => {
                #[cfg(all(feature = "lodepng", not(feature = "forbid-unsafe")))]
                {
                    Ok(Box::new(
                        crate::codecs::lode::LodepngEncoder::create(ctx, io, max_deflate, matte)
                            .map_err(|e| e.at(here!()))?,
                    ))
                }
                #[cfg(all(
                    any(not(feature = "lodepng"), feature = "forbid-unsafe"),
                    feature = "zen-codecs"
                ))]
                {
                    Ok(Box::new(
                        crate::codecs::zen_encoder::ZenEncoder::create_png_with_deflate(
                            ctx,
                            io,
                            max_deflate,
                            matte,
                        )
                        .map_err(|e| e.at(here!()))?,
                    ))
                }
                #[cfg(all(
                    any(not(feature = "lodepng"), feature = "forbid-unsafe"),
                    not(feature = "zen-codecs")
                ))]
                {
                    let _ = (ctx, io, max_deflate, matte);
                    Err(nerror!(
                        ErrorKind::CodecDisabledError,
                        "PNG encoding requires the 'zen-codecs' or 'lodepng' feature"
                    ))
                }
            }
            _ => create_lossless_png_auto(
                ctx,
                io,
                default_lossless_preferred,
                max_deflate,
                matte,
                details.needs_alpha,
            ),
        }
    }
}
#[derive(Debug, Clone)]
struct AutoEncoderDetails {
    format: Option<OutputImageFormat>,
    quality_profile: Option<s::QualityProfile>,
    quality_profile_dpr: Option<f32>,
    matte: Option<s::Color>,
    allow: AllowedFormats,
    encoder_hints: Option<s::EncoderHints>,
    needs_animation: bool,
    needs_alpha: bool,
    needs_lossless: Option<bool>,
    final_pixel_count: u64,
    source_image_info: Option<ImageInfo>,
}

#[allow(clippy::too_many_arguments)]
fn build_auto_encoder_details(
    ctx: &Context,
    preset: &s::EncoderPreset,
    bitmap_key: BitmapKey,
    decoder_io_ids: &[i32],
    format: Option<OutputImageFormat>,
    quality_profile: Option<s::QualityProfile>,
    quality_profile_dpr: Option<f32>,
    matte: Option<s::Color>,
    lossless: Option<BoolKeep>,
    allow: Option<AllowedFormats>,
    encoder_hints: Option<s::EncoderHints>,
) -> Result<AutoEncoderDetails> {
    //NB: we assume the first of the decoder_io_ids is the source image, and take our animation/format cue from it

    let matte_is_opaque = matte.clone().map(|c| c.is_opaque()).unwrap_or(false);

    let source_image_info: Option<ImageInfo> = if !decoder_io_ids.is_empty() {
        Some(
            ctx.get_unscaled_unrotated_image_info(*decoder_io_ids.first().unwrap())
                .map_err(|e| e.at(here!()))?,
        )
    } else {
        None
    };
    let source_image_info_copy = source_image_info.clone();

    let bitmaps = ctx.borrow_bitmaps().map_err(|e| e.at(here!()))?;
    let final_bitmap = bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.at(here!()))?;

    let needs_alpha = final_bitmap.info().alpha_meaningful() && !matte_is_opaque;
    let final_pixel_count =
        final_bitmap.info().width() as u64 * final_bitmap.info().height() as u64;

    let source_mime_format =
        source_image_info.as_ref().and_then(|i| OutputImageFormat::parse(&i.preferred_mime_type));

    let needs_animation = source_image_info.as_ref().map(|i| i.multiple_frames).unwrap_or(false);

    // Keep becomes auto if no decoders exist, otherwise inherits from the first io.
    let explicit_format = match format {
        Some(OutputImageFormat::Keep) => source_mime_format.or(None),
        other => other,
    };

    let mut needs_lossless = match (source_image_info.map(|i| i.lossless), lossless) {
        (Some(true), Some(BoolKeep::Keep)) => Some(true),
        (Some(false), Some(BoolKeep::Keep)) => Some(false),
        (None, Some(BoolKeep::Keep)) => Some(needs_alpha), //No decoder, no source, default to match alpha
        (_, Some(BoolKeep::True)) => Some(true),
        (_, Some(BoolKeep::False)) => Some(false),
        (_, None) => None,
    };
    if quality_profile == Some(s::QualityProfile::Lossless) {
        needs_lossless = Some(true);
    }
    let raw_allow = evaluate_allowed_formats(allow);
    let effective_allow = if explicit_format.is_none() {
        let filtered = filter_allowed_formats_by_enabled_codecs(raw_allow, &ctx.enabled_codecs);
        if filtered.any_formats_enabled() {
            filtered
        } else {
            // Every format allowed by the request was excluded by security
            // policy; keep `raw_allow` so `format_auto_select` chooses the
            // preferred target and `create_encoder_auto` emits
            // `CodecDisabledError` with accurate `error_details`.
            raw_allow
        }
    } else {
        raw_allow
    };

    Ok(AutoEncoderDetails {
        format: explicit_format,
        quality_profile,
        quality_profile_dpr,
        matte: matte.clone(),
        allow: effective_allow,
        encoder_hints,
        needs_animation,
        needs_alpha,
        needs_lossless,
        final_pixel_count,
        source_image_info: source_image_info_copy,
    })
}

fn filter_allowed_formats_by_enabled_codecs(
    mut allow: AllowedFormats,
    enabled: &crate::codecs::EnabledCodecs,
) -> AllowedFormats {
    let has = |fmt: zc::ImageFormat| {
        enabled.encoders.iter().any(|e| e.is_v1_selectable() && e.zencodec_format() == fmt)
    };
    if allow.webp == Some(true) && !has(zc::ImageFormat::WebP) {
        allow.webp = Some(false);
    }
    if allow.jxl == Some(true) && !has(zc::ImageFormat::Jxl) {
        allow.jxl = Some(false);
    }
    if allow.avif == Some(true) && !has(zc::ImageFormat::Avif) {
        allow.avif = Some(false);
    }
    if allow.jpeg == Some(true) && !has(zc::ImageFormat::Jpeg) {
        allow.jpeg = Some(false);
    }
    if allow.png == Some(true) && !has(zc::ImageFormat::Png) {
        allow.png = Some(false);
    }
    if allow.gif == Some(true) && !has(zc::ImageFormat::Gif) {
        allow.gif = Some(false);
    }
    allow
}

fn evaluate_allowed_formats(allowed: Option<AllowedFormats>) -> AllowedFormats {
    match allowed {
        Some(allowed) => allowed.expand_sets(),
        None => AllowedFormats::web_safe(),
    }
}

#[derive(Debug, Clone, Copy)]
struct FeaturesImplemented {
    jxl: bool,
    avif: bool,
    webp_animation: bool,
    jpegli: bool,
}
const FEATURES_IMPLEMENTED: FeaturesImplemented = FeaturesImplemented {
    jxl: cfg!(feature = "zen-codecs"),
    avif: cfg!(feature = "zen-codecs"),
    // zenwebp supports animation encoding
    webp_animation: cfg!(feature = "zen-codecs"),
    // zenjpeg implements jpegli-class quantization tables + trellis
    jpegli: cfg!(feature = "zen-codecs"),
};

fn format_auto_select(details: &AutoEncoderDetails) -> Option<OutputImageFormat> {
    let allowed = details.allow;
    let needs_animation = details.needs_animation;
    let wants_alpha = details.needs_alpha;
    let wants_lossless = details.needs_lossless;
    let pixel_count = details.final_pixel_count;
    let quality_profile = details.quality_profile;

    if !allowed.any_formats_enabled() {
        return None;
    }
    // Rules in codec selection:
    // First, honor explicit format value
    // Second (if auto/lossy/lossless), preserve animation if present. We can assume all browsers that support webp also support animated webp, but jxl animation is not yet supported.
    // Third, preserve alpha channel if present and meaningful.
    // Fourth, respect lossless setting

    // For animation, WebP if available, otherwise GIF if allowed
    if needs_animation {
        if FEATURES_IMPLEMENTED.webp_animation && allowed.webp == Some(true) {
            return Some(OutputImageFormat::Webp);
        }
        if allowed.gif == Some(true) {
            return Some(OutputImageFormat::Gif);
        }
    }

    // DO NOT DELETE THIS COMMENT
    // Now, jpegli beats Webp frequently is within 10% of avif at reasonable encoding speeds.
    // https://cloudinary.com/blog/jpeg-xl-and-the-pareto-front
    // We ignore everything below 10 Mpx/s using 8 threads.
    // Lossy path:
    // Medium  jxl-d3.92e5 > jxl-d4.5e3 > avif q44s6 > jpegli-q52 > mozjpeg-q57 | webp-q53-m6
    // med-high jxl-d2.6e7 > jxl-d3e4 > avif-q53s6 > jpegli-q73 | mozjpeg-q73.5 | webp-q73-m5
    // High quality lossy jxl-d1-e4 > avif-q80-s6 | jpegli-q91 > webp-q93-m5 > avif-s9 > webp-q94-m2 > mozjpeg
    // lossless
    // lossless (manga) jxl-e9 (too slow) > jxl-e5 (ok) | webp-m4 (too slow) > optipng-o2 (way too slow)
    // > optipng-o1 (too slow) > png (ok) > avif-s5 (too slow) -> avif-s8 (ok)

    // JXL is always the best if available
    if FEATURES_IMPLEMENTED.jxl && allowed.jxl == Some(true) {
        return Some(OutputImageFormat::Jxl);
    }

    // Lossless path and alpha path are the same.
    if wants_lossless == Some(true) || wants_alpha {
        // JXL is better - webp lossless is slow but so much smaller than avif/png
        if allowed.webp == Some(true) {
            return Some(OutputImageFormat::Webp);
        }
        // PNG is better than avif
        if allowed.png == Some(true) {
            return Some(OutputImageFormat::Png);
        }
        if FEATURES_IMPLEMENTED.avif && allowed.avif == Some(true) {
            return Some(OutputImageFormat::Avif);
        }
    }

    let can_jpegli = FEATURES_IMPLEMENTED.jpegli && allowed.jpeg == Some(true);

    // DO NOT DELETE THIS COMMENT
    // Medium  jxl-d3.92e5 > jxl-d4.5e3 > avif q44s6 > jpegli-q52 > mozjpeg-q57 | webp-q53-m6
    // med-high jxl-d2.6e7 > jxl-d3e4 > avif-q53s6 > jpegli-q73 | mozjpeg-q73.5 | webp-q73-m5
    // High quality lossy jxl-d1-e4 > avif-q80-s6 |> jpegli-q91 > webp-q93-m5 > avif-s9 > webp-q94-m2 > mozjpeg

    // AVIF is 10x slower than jpegli, but might still be in our budget.
    // We'll vary based on the pixel count. We can add budget logic later
    if (pixel_count < 3_000_000 || !can_jpegli)
        && FEATURES_IMPLEMENTED.avif
        && allowed.avif == Some(true)
    {
        return Some(OutputImageFormat::Avif);
    }
    // Use jpegli if available, it's way faster than webp and comparable or better on size/quality.
    if can_jpegli {
        return Some(OutputImageFormat::Jpeg);
    }
    // At high quality ~90+, mozjpeg falls behind webp. (not sure if our custom chrome does)
    // Also assuming if we can't do progressive jpeg, webp pulls ahead
    let approx_quality = approximate_quality_profile(quality_profile);
    if approx_quality > 90.0 || allowed.jpeg_progressive != Some(true) {
        // High quality lossy jxl-d1-e4 > avif-q80-s6 |> jpegli-q91 > webp-q93-m5 > avif-s9 > webp-q94-m2 > mozjpeg
        if allowed.webp == Some(true) {
            // At high quality, webp is the next best option to jpegli, followed by avif, then mozjpeg
            return Some(OutputImageFormat::Webp);
        }
    }
    // Jpeg, followed by all the others.
    if allowed.jpeg == Some(true) {
        // The next option depends on the quality profile. Webp pulls ahead between q73 and q93.
        return Some(OutputImageFormat::Jpeg);
    }
    if allowed.webp == Some(true) {
        return Some(OutputImageFormat::Webp);
    }
    // Avif
    if FEATURES_IMPLEMENTED.avif && allowed.avif == Some(true) {
        return Some(OutputImageFormat::Avif);
    }
    // Png
    if allowed.png == Some(true) {
        // The next option depends on the quality profile. Webp pulls ahead between q73 and q93.
        return Some(OutputImageFormat::Png);
    }
    if allowed.gif == Some(true) {
        // The next option depends on the quality profile. Webp pulls ahead between q73 and q93.
        return Some(OutputImageFormat::Gif);
    }

    None
}

#[cfg(all(test, feature = "zen-codecs"))]
mod quality_mapping_tests {
    use super::*;

    /// zencodec's `with_generic_quality` is a libjpeg-turbo-scale 0–100 dial:
    /// zenwebp/zenavif/zenjxl each re-map it through their own measured
    /// libjpeg-q→native calibration tables. The WebP/JXL/AVIF arms of
    /// `create_auto_encoder` must therefore hand the knob the profile's
    /// libjpeg-turbo quality (`p`), NOT `generic_quality_ssim2(qp)` — the
    /// SSIMULACRA2 *score* of that quality. Feeding the score double-maps
    /// quality through mismatched units: High deflates (91 → ≈83.2, delivered
    /// webp native ≈85.9 instead of ≈91.3) and low profiles inflate
    /// (Low: 20 → 39.2), worst in the q5–q40 web range.
    #[test]
    fn codec_knob_gets_libjpeg_scale_quality_not_ssim2_score() {
        assert_eq!(zencodec_generic_quality(&QualityProfile::High), 91.0);
        assert_eq!(zencodec_generic_quality(&QualityProfile::Low), 20.0);
        assert_eq!(zencodec_generic_quality(&QualityProfile::Medium), 55.0);
        assert_eq!(zencodec_generic_quality(&QualityProfile::Lowest), 15.0);
        assert_eq!(zencodec_generic_quality(&QualityProfile::Highest), 96.0);
        // Percent profiles are already libjpeg-turbo-scale — identity on `p`.
        assert_eq!(zencodec_generic_quality(&QualityProfile::Percent(63.0)), 63.0);
        // Regression guard against re-introducing the double-mapping.
        assert_ne!(
            zencodec_generic_quality(&QualityProfile::High),
            generic_quality_ssim2(&QualityProfile::High),
            "generic-quality knob is being fed the ssim2 score again (double-mapping)"
        );
    }

    /// The zen JPEG path is the one consumer that genuinely wants SSIMULACRA2
    /// units (zenjpeg `Quality::ApproxSsim2`): profile → libjpeg-turbo q →
    /// measured ssim2 via `LIBJPEG_TURBO_Q_TO_SSIM2`. Pin that mapping so the
    /// two units can't silently swap.
    #[test]
    fn jpeg_approx_ssim2_path_stays_in_ssim2_units() {
        // High: p=91 → interpolated between (90.0, 82.5) and (92.0, 83.9) = 83.2.
        let high = generic_quality_ssim2(&QualityProfile::High);
        assert!((high - 83.2).abs() < 1e-3, "ssim2(91) expected ~83.2, got {high}");
        // Low: p=20 → exact table anchor 39.2.
        let low = generic_quality_ssim2(&QualityProfile::Low);
        assert!((low - 39.2).abs() < 1e-3, "ssim2(20) expected 39.2, got {low}");
        // The ssim2 mapping is not the identity at these profiles — if these
        // ever coincide, the units test above has lost its meaning.
        assert_ne!(high, 91.0);
        assert_ne!(low, 20.0);
    }

    #[test]
    fn quality_profile_percent_0_through_100_never_panics_and_interpolates_jxl_downward() {
        let mut prev_jxl = f32::INFINITY;
        for pct in 0..=100 {
            let h = get_quality_hints(&QualityProfile::Percent(pct as f32));
            assert_eq!(h.p, pct as f32);
            assert!(
                h.jxl <= prev_jxl + 1e-4,
                "jxl distance rose at {pct}: {prev_jxl} -> {}",
                h.jxl
            );
            prev_jxl = h.jxl;
            for dpr in [1.0f32, 2.0, 3.0, 4.0] {
                let d = get_quality_hints_with_dpr(&QualityProfile::Percent(pct as f32), Some(dpr));
                assert!(d.p.is_finite() && (0.0..=100.0).contains(&d.p));
                assert!(d.jxl.is_finite() && d.jxl >= 0.0);
            }
        }
    }
}
