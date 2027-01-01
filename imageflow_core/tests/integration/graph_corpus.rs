//! Shared Pure safe-Rust graph & compositing test corpus.
//!
//! Included by both:
//! - `imageflow_core/tests/integration/graph_parity.rs` (Pure safe-Rust snapshot + raw `CaptureBitmapKey` checks)
//! - `imageflow_abi/tests/abi_release_parity.rs` (dynamically-linked C ABI side-by-side comparison vs pinned prior releases)
//!
//! Uses only `imageflow_types` + codec dev-dependencies (zero `imageflow_core` internals,
//! zero `unsafe`) so every crate stays `#![forbid(unsafe_code)]`.

#![allow(dead_code)]

use imageflow_types::{
    AllowedFormats, BoolKeep, Color, ColorFilterSrgb, ColorSrgb, CommandStringKind,
    CompositingMode, Constraint, ConstraintGravity, ConstraintMode, Edge, EdgeKind, EncoderHints,
    EncoderPreset, Execute001, Filter, Framewise, GifEncoderHints, Graph, JpegEncoderHints,
    JpegEncoderStyle, Node, OutputImageFormat, PixelFormat, PngBitDepth, PngEncoderHints,
    PngEncoderStyle, QualityProfile, ResampleHints, ResampleWhen, RoundCornersMode,
    ScalingFloatspace, SharpenWhen, Watermark, WatermarkConstraintBox, WatermarkConstraintMode,
    WebpEncoderHints,
};
use std::collections::HashMap;
use std::sync::OnceLock;
use zenpixels::{PixelBuf, PixelFormat as ZenPixelFormat, PixelView, SampleLayout};
use zensim::{PixelFormat as ZPixelFormat, StridedBytes, Zensim, ZensimProfile};

// ============================================================================
// Synthetic compositing-teasing & encoder-matrix fixtures
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FixtureId {
    /// 37x23 opaque RGB PNG: 4 asymmetric primaries, 1px corner markers, gradient, 1px stripe.
    QuadRgbOpaquePng,
    /// 37x23 opaque JPEG (q=95 4:4:4): same pattern, forces Bgr32 (alpha_meaningful=false).
    QuadRgbOpaqueJpg,
    /// 37x23 RGBA PNG: 8-step alpha ramp (0,1,17,64,128,191,254,255) + dirty-RGB transparent pixels.
    AlphaStressDirtyRgbPng,
    /// 29x19 RGBA PNG: perpendicular alpha bands + complementary colors + dirty-RGB transparent margin.
    AlphaOverlayPerpPng,
    /// 32x32 opaque RGB PNG: 1px B/W checkerboard (top) + 1px Red/Cyan stripes (bottom).
    CheckerLinearSrgbPng,
    /// 41x27 opaque RGB PNG: asymmetric white/near-white border around colorful asymmetric core.
    TrimWhitespaceAsymPng,
    /// 15x11 RGBA PNG: semi-transparent watermark badge with diagonal stroke & 1px border.
    TinyWatermarkBadgePng,
    /// 24x18 2-frame animated GIF with transparency and shifted colored shapes.
    Animated2FrameGif,
    /// 96x64 opaque RGB PNG: smooth gradients, saturated chroma, diagonal edges, micro-texture.
    EncPhotoRichPng,
    /// 96x64 opaque JPEG (q=95 4:4:4) of `EncPhotoRichPng`: forces Bgr32 + lossless=false.
    EncPhotoRichJpg,
    /// 96x64 RGBA PNG: 8-step alpha ramp + dirty-RGB transparent bands + AA strokes + gradients.
    EncAlphaMattePng,
    /// 96x64 RGBA PNG: sharp flat UI blocks, 1px borders, grid/text-like strokes, badge corners.
    EncUiGraphicsPng,
    /// 96x64 opaque neutral grayscale RGB PNG: smooth ramp, step wedge, 1px hatch.
    EncGrayscalePng,
}

impl FixtureId {
    pub fn dims(self) -> (u32, u32) {
        match self {
            FixtureId::QuadRgbOpaquePng
            | FixtureId::QuadRgbOpaqueJpg
            | FixtureId::AlphaStressDirtyRgbPng => (37, 23),
            FixtureId::AlphaOverlayPerpPng => (29, 19),
            FixtureId::CheckerLinearSrgbPng => (32, 32),
            FixtureId::TrimWhitespaceAsymPng => (41, 27),
            FixtureId::TinyWatermarkBadgePng => (15, 11),
            FixtureId::Animated2FrameGif => (24, 18),
            FixtureId::EncPhotoRichPng
            | FixtureId::EncPhotoRichJpg
            | FixtureId::EncAlphaMattePng
            | FixtureId::EncUiGraphicsPng
            | FixtureId::EncGrayscalePng => (96, 64),
        }
    }

    /// Compact identifier used in `zensim-regress` `.checksums` `vs src:<name>` annotations.
    pub fn short_name(self) -> &'static str {
        match self {
            FixtureId::QuadRgbOpaquePng => "quad_png",
            FixtureId::QuadRgbOpaqueJpg => "quad_jpg",
            FixtureId::AlphaStressDirtyRgbPng => "alpha_dirty",
            FixtureId::AlphaOverlayPerpPng => "alpha_perp",
            FixtureId::CheckerLinearSrgbPng => "checker",
            FixtureId::TrimWhitespaceAsymPng => "trim_asym",
            FixtureId::TinyWatermarkBadgePng => "badge",
            FixtureId::Animated2FrameGif => "anim_gif",
            FixtureId::EncPhotoRichPng => "enc_photo_png",
            FixtureId::EncPhotoRichJpg => "enc_photo_jpg",
            FixtureId::EncAlphaMattePng => "enc_alpha",
            FixtureId::EncUiGraphicsPng => "enc_ui",
            FixtureId::EncGrayscalePng => "enc_gray",
        }
    }
}

pub struct Fixtures {
    pub quad_rgb_opaque_png: Vec<u8>,
    pub quad_rgb_opaque_jpg: Vec<u8>,
    pub alpha_stress_dirty_rgb_png: Vec<u8>,
    pub alpha_overlay_perp_png: Vec<u8>,
    pub checker_linear_srgb_png: Vec<u8>,
    pub trim_whitespace_asym_png: Vec<u8>,
    pub tiny_watermark_badge_png: Vec<u8>,
    pub animated_2frame_gif: Vec<u8>,
    pub enc_photo_rich_png: Vec<u8>,
    pub enc_photo_rich_jpg: Vec<u8>,
    pub enc_alpha_matte_png: Vec<u8>,
    pub enc_ui_graphics_png: Vec<u8>,
    pub enc_grayscale_png: Vec<u8>,
}

impl Fixtures {
    pub fn global() -> &'static Fixtures {
        static FIXTURES: OnceLock<Fixtures> = OnceLock::new();
        FIXTURES.get_or_init(Fixtures::generate)
    }

    pub fn bytes(&self, id: FixtureId) -> &[u8] {
        match id {
            FixtureId::QuadRgbOpaquePng => &self.quad_rgb_opaque_png,
            FixtureId::QuadRgbOpaqueJpg => &self.quad_rgb_opaque_jpg,
            FixtureId::AlphaStressDirtyRgbPng => &self.alpha_stress_dirty_rgb_png,
            FixtureId::AlphaOverlayPerpPng => &self.alpha_overlay_perp_png,
            FixtureId::CheckerLinearSrgbPng => &self.checker_linear_srgb_png,
            FixtureId::TrimWhitespaceAsymPng => &self.trim_whitespace_asym_png,
            FixtureId::TinyWatermarkBadgePng => &self.tiny_watermark_badge_png,
            FixtureId::Animated2FrameGif => &self.animated_2frame_gif,
            FixtureId::EncPhotoRichPng => &self.enc_photo_rich_png,
            FixtureId::EncPhotoRichJpg => &self.enc_photo_rich_jpg,
            FixtureId::EncAlphaMattePng => &self.enc_alpha_matte_png,
            FixtureId::EncUiGraphicsPng => &self.enc_ui_graphics_png,
            FixtureId::EncGrayscalePng => &self.enc_grayscale_png,
        }
    }

    /// Decode a fixture into normalized RGBA8 frames (used as the uncompressed
    /// source reference when measuring `ssim2(src, encoded)`).
    pub fn decoded_source(&self, id: FixtureId) -> Vec<DecodedFrame> {
        decode_any_frames(self.bytes(id))
            .unwrap_or_else(|e| panic!("decode fixture {id:?} failed: {e}"))
    }

    fn generate() -> Fixtures {
        let (quad_rgb, quad_w, quad_h) = gen_quad_rgb_pixels();
        let quad_rgb_opaque_png =
            zenpng::encode_rgb8(quad_w, quad_h, &quad_rgb).expect("encode quad PNG").into_vec();
        let quad_rgb_opaque_jpg = encode_jpeg_rgb(quad_w, quad_h, &quad_rgb);

        let (alpha_rgba, aw, ah) = gen_alpha_stress_dirty_rgb_pixels();
        let alpha_stress_dirty_rgb_png =
            zenpng::encode_rgba8(aw, ah, &alpha_rgba).expect("encode alpha stress PNG").into_vec();

        let (ov_rgba, ow, oh) = gen_alpha_overlay_perp_pixels();
        let alpha_overlay_perp_png =
            zenpng::encode_rgba8(ow, oh, &ov_rgba).expect("encode overlay PNG").into_vec();

        let (chk_rgb, cw, ch) = gen_checker_linear_srgb_pixels();
        let checker_linear_srgb_png =
            zenpng::encode_rgb8(cw, ch, &chk_rgb).expect("encode checker PNG").into_vec();

        let (trim_rgb, tw, th) = gen_trim_whitespace_asym_pixels();
        let trim_whitespace_asym_png =
            zenpng::encode_rgb8(tw, th, &trim_rgb).expect("encode trim PNG").into_vec();

        let (badge_rgba, bw, bh) = gen_tiny_watermark_badge_pixels();
        let tiny_watermark_badge_png =
            zenpng::encode_rgba8(bw, bh, &badge_rgba).expect("encode badge PNG").into_vec();

        let animated_2frame_gif = gen_animated_2frame_gif();

        let (enc_photo_rgb, pw, ph) = gen_enc_photo_rich_pixels();
        let enc_photo_rich_png =
            zenpng::encode_rgb8(pw, ph, &enc_photo_rgb).expect("encode enc_photo PNG").into_vec();
        let enc_photo_rich_jpg = encode_jpeg_rgb(pw, ph, &enc_photo_rgb);

        let (enc_alpha_rgba, eaw, eah) = gen_enc_alpha_matte_pixels();
        let enc_alpha_matte_png = zenpng::encode_rgba8(eaw, eah, &enc_alpha_rgba)
            .expect("encode enc_alpha PNG")
            .into_vec();

        let (enc_ui_rgba, euw, euh) = gen_enc_ui_graphics_pixels();
        let enc_ui_graphics_png =
            zenpng::encode_rgba8(euw, euh, &enc_ui_rgba).expect("encode enc_ui PNG").into_vec();

        let (enc_gray_rgb, egw, egh) = gen_enc_grayscale_pixels();
        let enc_grayscale_png =
            zenpng::encode_rgb8(egw, egh, &enc_gray_rgb).expect("encode enc_gray PNG").into_vec();

        Fixtures {
            quad_rgb_opaque_png,
            quad_rgb_opaque_jpg,
            alpha_stress_dirty_rgb_png,
            alpha_overlay_perp_png,
            checker_linear_srgb_png,
            trim_whitespace_asym_png,
            tiny_watermark_badge_png,
            animated_2frame_gif,
            enc_photo_rich_png,
            enc_photo_rich_jpg,
            enc_alpha_matte_png,
            enc_ui_graphics_png,
            enc_grayscale_png,
        }
    }
}

/// 96x64 opaque RGB: smooth radial/linear gradients, saturated non-primaries,
/// diagonal anti-aliased edges, micro-texture patch, and low-contrast shadow ramp.
fn gen_enc_photo_rich_pixels() -> (Vec<u8>, u32, u32) {
    let (w, h) = (96u32, 64u32);
    let mut buf = vec![0u8; (w * h * 3) as usize];
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / (w - 1) as f32;
            let fy = y as f32 / (h - 1) as f32;
            let dx = fx - 0.35;
            let dy = fy - 0.45;
            let dist = (dx * dx + dy * dy).sqrt();

            let mut r = (30.0 + 210.0 * (1.0 - dist * 1.1).clamp(0.0, 1.0) + 18.0 * fx) as i32;
            let mut g = (25.0 + 180.0 * fy + 40.0 * (fx * std::f32::consts::PI * 2.0).sin()) as i32;
            let mut b = (200.0 * (1.0 - fy) + 45.0 * (dist * 10.0).cos()) as i32;

            // High-frequency fine texture patch in top-right (teases chroma subsampling & DCT)
            if (62..92).contains(&x) && (4..28).contains(&y) {
                let wave = (((x * 3 + y * 5) % 7) as i32 - 3) * 26;
                r = 165 + wave;
                g = 75 - wave / 2;
                b = 110 + (((x ^ y) & 3) as i32) * 32;
            }
            // Diagonal crisp color boundary (teases ringing & 4:2:0 chroma bleed)
            if (x as i32 - y as i32 * 3 / 2).abs() <= 1 && y >= 24 {
                r = 248;
                g = 42;
                b = 18;
            }
            // Low-contrast shadow ramp along bottom-left (teases quantization banding)
            if x < 44 && y >= 48 {
                let v = (12 + (x * 48) / 44) as i32;
                r = v;
                g = v + 3;
                b = v + 7;
            }

            let i = ((y * w + x) * 3) as usize;
            buf[i] = r.clamp(0, 255) as u8;
            buf[i + 1] = g.clamp(0, 255) as u8;
            buf[i + 2] = b.clamp(0, 255) as u8;
        }
    }
    (buf, w, h)
}

/// 96x64 RGBA: 8-step alpha ramp, dirty-RGB transparent zones, AA diagonal strokes,
/// and smooth semi-transparent color gradient.
fn gen_enc_alpha_matte_pixels() -> (Vec<u8>, u32, u32) {
    let (w, h) = (96u32, 64u32);
    let alphas: [u8; 8] = [0, 1, 17, 64, 128, 191, 254, 255];
    let mut buf = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let band = ((x as usize) * alphas.len()) / (w as usize);
            let mut a = alphas[band.min(alphas.len() - 1)];
            let px = if a == 0 {
                // Dirty RGB under alpha==0 catches missing premultiplication on matte/lossy encoders
                if (x + y) % 2 == 0 {
                    [255, 0, 255, 0]
                } else {
                    [0, 255, 0, 0]
                }
            } else if (36..56).contains(&x) && (20..44).contains(&y) {
                // Inner transparent hole with dirty cyan RGB
                [0, 255, 255, 0]
            } else {
                let r = ((x * 240) / (w - 1)) as u8;
                let g = (230u32.saturating_sub((y * 210) / (h - 1))) as u8;
                let b = (((x + y) * 190) / (w + h - 2) + 40).min(255) as u8;
                // Anti-aliased diagonal stroke
                if (x as i32 - y as i32).abs() <= 2 {
                    a = a.saturating_add(40);
                }
                [r, g, b, a]
            };
            let i = ((y * w + x) * 4) as usize;
            buf[i..i + 4].copy_from_slice(&px);
        }
    }
    (buf, w, h)
}

/// 96x64 RGBA: sharp UI panels, 1px borders, thin grid/glyph strokes, transparent corners.
fn gen_enc_ui_graphics_pixels() -> (Vec<u8>, u32, u32) {
    let (w, h) = (96u32, 64u32);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let corner_cut = (x < 6 && y < 6 && x + y < 6)
                || (x >= w - 6 && y < 6 && (w - 1 - x) + y < 6)
                || (x < 6 && y >= h - 6 && x + (h - 1 - y) < 6)
                || (x >= w - 6 && y >= h - 6 && (w - 1 - x) + (h - 1 - y) < 6);
            let px = if corner_cut {
                [255, 0, 255, 0]
            } else if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
                [28, 36, 48, 255]
            } else if y < 14 {
                // Header bar with 1px white glyph-like ticks
                if (4..=9).contains(&y)
                    && (x % 6 == 2 || (y == 6 && x % 6 == 3))
                    && (8..70).contains(&x)
                {
                    [255, 255, 255, 255]
                } else {
                    [34, 96, 210, 255]
                }
            } else if (8..44).contains(&x) && (20..56).contains(&y) {
                // Warm card with 1px border and crisp grid lines
                if x == 8 || x == 43 || y == 20 || y == 55 {
                    [180, 70, 20, 255]
                } else if x % 8 == 0 || y % 8 == 0 {
                    [240, 200, 120, 255]
                } else {
                    [252, 244, 224, 255]
                }
            } else if (52..88).contains(&x) && (20..56).contains(&y) {
                // Semi-transparent teal pill over dark grid
                if (x + y) % 5 == 0 {
                    [20, 220, 180, 180]
                } else {
                    [18, 120, 140, 220]
                }
            } else {
                [242, 244, 248, 255]
            };
            let i = ((y * w + x) * 4) as usize;
            buf[i..i + 4].copy_from_slice(&px);
        }
    }
    (buf, w, h)
}

/// 96x64 opaque neutral grayscale RGB: smooth ramp + 8-step wedge + 1px hatch.
fn gen_enc_grayscale_pixels() -> (Vec<u8>, u32, u32) {
    let (w, h) = (96u32, 64u32);
    let mut buf = vec![0u8; (w * h * 3) as usize];
    for y in 0..h {
        for x in 0..w {
            let v = if y < 24 {
                ((x * 255) / (w - 1)) as u8
            } else if y < 44 {
                let step = (x * 8) / w;
                ((step * 255) / 7) as u8
            } else if (x + y) % 2 == 0 {
                220
            } else {
                40
            };
            let i = ((y * w + x) * 3) as usize;
            buf[i] = v;
            buf[i + 1] = v;
            buf[i + 2] = v;
        }
    }
    (buf, w, h)
}

fn encode_jpeg_rgb(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let config =
        zenjpeg::encoder::EncoderConfig::ycbcr(95.0, zenjpeg::encoder::ChromaSubsampling::None);
    let mut enc = config
        .encode_from_bytes(w, h, zenjpeg::encoder::PixelLayout::Rgb8Srgb)
        .expect("jpeg encoder");
    enc.push_packed(rgb, enough::Unstoppable).expect("jpeg push");
    enc.finish().expect("jpeg finish")
}

/// 37x23 opaque RGB: 4 distinct primaries + smooth diagonal + 1px checkerboard strip + corner pips.
fn gen_quad_rgb_pixels() -> (Vec<u8>, u32, u32) {
    let (w, h) = (37u32, 23u32);
    let mut buf = vec![0u8; (w * h * 3) as usize];
    for y in 0..h {
        for x in 0..w {
            let mut px = if y >= h - 4 {
                // High-contrast 1px alternating B/W (left) and R/C (right) strip
                if x < w / 2 {
                    if (x + y) % 2 == 0 {
                        [255, 255, 255]
                    } else {
                        [0, 0, 0]
                    }
                } else if (x + y) % 2 == 0 {
                    [255, 0, 0]
                } else {
                    [0, 255, 255]
                }
            } else if y < h / 2 && x < w / 2 {
                // TL: pure red with gentle horizontal ramp
                [255, ((x * 6) as u8).min(120), 10]
            } else if y < h / 2 {
                // TR: pure green with vertical ramp
                [15, 240, ((y * 16) as u8).min(200)]
            } else if x < w / 2 {
                // BL: pure blue with diagonal ramp
                [((x * 10) as u8).min(180), 30, 250]
            } else {
                // BR: asymmetric non-primary (0x18, 0x7A, 0xE4) modulated
                [
                    0x18u8.saturating_add((x % 7) as u8 * 8),
                    0x7A,
                    0xE4u8.saturating_sub((y % 5) as u8 * 10),
                ]
            };
            // 1px distinct corner markers to catch any orientation/offset/stride error
            if x == 0 && y == 0 {
                px = [255, 0, 0];
            } else if x == w - 1 && y == 0 {
                px = [0, 255, 0];
            } else if x == 0 && y == h - 1 {
                px = [0, 0, 255];
            } else if x == w - 1 && y == h - 1 {
                px = [255, 255, 0];
            }
            let i = ((y * w + x) * 3) as usize;
            buf[i..i + 3].copy_from_slice(&px);
        }
    }
    (buf, w, h)
}

/// 37x23 RGBA: 8-level alpha ramp + vivid colors + dirty-RGB transparent pixels (magenta & neon green).
fn gen_alpha_stress_dirty_rgb_pixels() -> (Vec<u8>, u32, u32) {
    let (w, h) = (37u32, 23u32);
    let alphas: [u8; 8] = [0, 1, 17, 64, 128, 191, 254, 255];
    let colors: [[u8; 3]; 4] = [
        [255, 40, 10],  // vivid orange-red
        [10, 240, 200], // vivid aqua
        [208, 32, 240], // vivid purple
        [248, 224, 16], // vivid yellow
    ];
    let mut buf = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let band = ((x as usize) * alphas.len()) / (w as usize);
            let a = alphas[band.min(alphas.len() - 1)];
            let px = if a == 0 {
                // Dirty RGB under alpha == 0 catches missing premultiplication immediately!
                if (x + y) % 2 == 0 {
                    [255, 0, 255, 0]
                } else {
                    [0, 255, 0, 0]
                }
            } else if y == 0 && x == w - 1 {
                [0, 255, 0, 255]
            } else if y == h - 1 && x == w - 1 {
                [255, 255, 0, 255]
            } else {
                let c = colors[((y as usize) * colors.len() / (h as usize)).min(3)];
                // Add an inner transparent hole with dirty magenta RGB right in the center
                if (14..=19).contains(&x) && (8..=13).contains(&y) {
                    [255, 0, 255, 0]
                } else {
                    [c[0], c[1], c[2], a]
                }
            };
            let i = ((y * w + x) * 4) as usize;
            buf[i..i + 4].copy_from_slice(&px);
        }
    }
    (buf, w, h)
}

/// 29x19 RGBA: perpendicular alpha bands + complementary colors + dirty-RGB transparent margin.
fn gen_alpha_overlay_perp_pixels() -> (Vec<u8>, u32, u32) {
    let (w, h) = (29u32, 19u32);
    let alphas: [u8; 5] = [0, 64, 128, 192, 255];
    let mut buf = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let px = if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
                // Dirty-RGB transparent border except asymmetric corner pips
                if x == 0 && y == 0 {
                    [255, 30, 30, 255]
                } else if x == w - 1 && y == h - 1 {
                    [30, 30, 255, 200]
                } else {
                    [0, 255, 255, 0]
                }
            } else {
                let band = ((y as usize) * alphas.len()) / (h as usize);
                let a = alphas[band.min(alphas.len() - 1)];
                if a == 0 {
                    [255, 255, 0, 0] // dirty yellow under alpha == 0
                } else {
                    let r = ((x * 255) / (w - 1)) as u8;
                    let g = 255u8.saturating_sub(((y * 255) / (h - 1)) as u8);
                    let b = if (x + y) % 3 == 0 { 240 } else { 40 };
                    [r, g, b, a]
                }
            };
            let i = ((y * w + x) * 4) as usize;
            buf[i..i + 4].copy_from_slice(&px);
        }
    }
    (buf, w, h)
}

/// 32x32 opaque RGB: 1px B/W checkerboard (top half) + 1px Red/Cyan stripes (bottom half).
fn gen_checker_linear_srgb_pixels() -> (Vec<u8>, u32, u32) {
    let (w, h) = (32u32, 32u32);
    let mut buf = vec![0u8; (w * h * 3) as usize];
    for y in 0..h {
        for x in 0..w {
            let px = if y < h / 2 {
                if (x + y) % 2 == 0 {
                    [255, 255, 255]
                } else {
                    [0, 0, 0]
                }
            } else if x % 2 == 0 {
                [255, 0, 0]
            } else {
                [0, 255, 255]
            };
            let i = ((y * w + x) * 3) as usize;
            buf[i..i + 3].copy_from_slice(&px);
        }
    }
    (buf, w, h)
}

/// 41x27 opaque RGB: asymmetric white/near-white margins (top=6, bottom=10, left=5, right=11).
fn gen_trim_whitespace_asym_pixels() -> (Vec<u8>, u32, u32) {
    let (w, h) = (41u32, 27u32);
    let mut buf = vec![255u8; (w * h * 3) as usize];
    for y in 0..h {
        for x in 0..w {
            let px = if (5..w - 11).contains(&x) && (6..h - 10).contains(&y) {
                [
                    (40 + (x - 5) * 8).min(255) as u8,
                    (220u32.saturating_sub((y - 6) * 14)) as u8,
                    if (x + y) % 2 == 0 { 200 } else { 50 },
                ]
            } else if (3..w - 9).contains(&x) && (4..h - 8).contains(&y) {
                // Near-white halo (#FDFDFD) within threshold=20
                [253, 253, 253]
            } else {
                [255, 255, 255]
            };
            let i = ((y * w + x) * 3) as usize;
            buf[i..i + 3].copy_from_slice(&px);
        }
    }
    (buf, w, h)
}

/// 15x11 RGBA: semi-transparent badge with diagonal stroke & 1px border.
fn gen_tiny_watermark_badge_pixels() -> (Vec<u8>, u32, u32) {
    let (w, h) = (15u32, 11u32);
    let mut buf = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let on_border = x == 0 || y == 0 || x == w - 1 || y == h - 1;
            let on_corner = (x == 0 || x == w - 1) && (y == 0 || y == h - 1);
            let on_diag = (x as i32 - y as i32).abs() <= 1;
            let px = if on_corner {
                [255, 0, 255, 0] // dirty-RGB transparent corner
            } else if on_border {
                [255, 255, 255, 220]
            } else if on_diag {
                [240, 60, 20, 200]
            } else {
                [20, 110, 230, 110]
            };
            let i = ((y * w + x) * 4) as usize;
            buf[i..i + 4].copy_from_slice(&px);
        }
    }
    (buf, w, h)
}

/// 24x18 2-frame animated GIF with transparent background and distinct asymmetric frames.
fn gen_animated_2frame_gif() -> Vec<u8> {
    let (w, h) = (24u16, 18u16);
    let mut f0 = vec![zengif::Rgba::new(0, 0, 0, 0); (w as usize) * (h as usize)];
    let mut f1 = vec![zengif::Rgba::new(0, 0, 0, 0); (w as usize) * (h as usize)];
    for y in 0..h as usize {
        for x in 0..w as usize {
            if (2..14).contains(&x) && (2..12).contains(&y) {
                f0[y * (w as usize) + x] = if x < 8 {
                    zengif::Rgba::new(230, 30, 40, 255)
                } else {
                    zengif::Rgba::new(30, 60, 240, 255)
                };
            }
            if (8..22).contains(&x) && (5..16).contains(&y) {
                f1[y * (w as usize) + x] = if y < 10 {
                    zengif::Rgba::new(20, 220, 70, 255)
                } else {
                    zengif::Rgba::new(240, 220, 20, 255)
                };
            }
        }
    }
    let frames = vec![zengif::FrameInput::new(w, h, 10, f0), zengif::FrameInput::new(w, h, 12, f1)];
    let config = zengif::EncoderConfig::new().repeat(zengif::Repeat::Infinite);
    zengif::encode_gif(frames, w, h, config, zengif::Limits::none(), &zengif::Unstoppable)
        .expect("encode animated GIF")
}

// ============================================================================
// Decoded pixel frames, canonical SHA-256 hashing, and side-by-side diffs
// ============================================================================

#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub w: u32,
    pub h: u32,
    /// Packed `w * h * 4` bytes in RGBA8 order.
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy)]
pub struct FrameDiff {
    pub dims_match: bool,
    pub max_ch_delta: [u8; 4],
    pub max_delta: u8,
    /// Max visually weighted delta: `max(|r*a - r'*a'|/255, |g*a - g'*a'|/255, |b*a - b'*a'|/255, |a - a'|)`.
    /// Separates invisible straight-RGB quantization at `alpha=1` from real visible compositing bugs.
    pub max_vis_delta: u8,
    pub differing_pixels: usize,
    pub total_pixels: usize,
    pub zero_alpha_rgb_diffs: usize,
    pub zensim_score: f64,
    pub ssim2_score: f64,
}

fn pixelbuf_to_decoded_frame(buf: PixelBuf, label: &str) -> Result<DecodedFrame, String> {
    let w = buf.width();
    let h = buf.height();
    let layout = buf.format().layout();
    let raw = buf
        .as_view()
        .to_contiguous_bytes()
        .map_err(|e| format!("{label} contiguous bytes: {e}"))?;
    let rgba = match layout {
        SampleLayout::RGBA8 => raw.into_owned(),
        SampleLayout::RGBX8 => {
            let mut out = raw.into_owned();
            for px in out.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
            out
        }
        SampleLayout::BGRA8 => {
            let mut out = Vec::with_capacity(raw.len());
            for px in raw.as_chunks::<4>().0 {
                out.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
            out
        }
        SampleLayout::BGRX8 => {
            let mut out = Vec::with_capacity(raw.len());
            for px in raw.as_chunks::<4>().0 {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
            out
        }
        SampleLayout::RGB8 => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for px in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        SampleLayout::BGR8 => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for px in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
            out
        }
        SampleLayout::GRAY8 => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for &g in raw.as_ref() {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        SampleLayout::GRAYA8 => {
            let mut out = Vec::with_capacity((w * h * 4) as usize);
            for px in raw.as_chunks::<2>().0 {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        other => return Err(format!("{label}: unsupported decoded layout {other:?}")),
    };
    Ok(DecodedFrame { w, h, rgba })
}

/// Identify the encoded output format extension from magic bytes.
pub fn output_format_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "png"
    } else if bytes.starts_with(b"GIF8") {
        "gif"
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        "jpg"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "webp"
    } else if bytes.starts_with(&[0xFF, 0x0A])
        || bytes.starts_with(&[0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' '])
    {
        "jxl"
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        "avif"
    } else {
        "bin"
    }
}

/// Decode PNG, GIF (all frames), JPEG, WebP, AVIF, or JXL output bytes into normalized RGBA8 frames.
pub fn decode_any_frames(bytes: &[u8]) -> Result<Vec<DecodedFrame>, String> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let img = zenpng::decode_rgba8(bytes).map_err(|e| format!("zenpng decode: {e}"))?;
        let w = img.width();
        let h = img.height();
        let rgba = img
            .as_view()
            .to_contiguous_bytes()
            .map_err(|e| format!("png contiguous: {e}"))?
            .into_owned();
        Ok(vec![DecodedFrame { w, h, rgba }])
    } else if bytes.starts_with(b"GIF8") {
        let (_meta, frames, _stats) =
            zengif::decode_gif(bytes, zengif::Limits::none(), &zengif::Unstoppable)
                .map_err(|e| format!("zengif decode: {e}"))?;
        let out = frames
            .into_iter()
            .map(|f| {
                let w = u32::from(f.width);
                let h = u32::from(f.height);
                let mut rgba = Vec::with_capacity((w * h * 4) as usize);
                for px in &f.pixels {
                    rgba.extend_from_slice(&[px.r, px.g, px.b, px.a]);
                }
                DecodedFrame { w, h, rgba }
            })
            .collect();
        Ok(out)
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        let dec = zenjpeg::decoder::Decoder::new()
            .decode(bytes, enough::Unstoppable)
            .map_err(|e| format!("zenjpeg decode: {e}"))?;
        let w = dec.width();
        let h = dec.height();
        let rgb = dec.pixels_u8().ok_or_else(|| "zenjpeg: no u8 pixels".to_owned())?;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        if rgb.len() == (w * h * 3) as usize {
            for px in rgb.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        } else if rgb.len() == (w * h * 4) as usize {
            rgba.extend_from_slice(rgb);
        } else if rgb.len() == (w * h) as usize {
            for &g in rgb {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        } else {
            return Err(format!("zenjpeg unexpected pixel len {} for {}x{}", rgb.len(), w, h));
        }
        Ok(vec![DecodedFrame { w, h, rgba }])
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let cfg = zenwebp::DecodeConfig::default();
        let img = zenwebp::DecodeRequest::new(&cfg, bytes)
            .decode_rgba()
            .map_err(|e| format!("zenwebp decode: {e}"))?;
        let w = img.width();
        let h = img.height();
        let rgba = img
            .as_view()
            .to_contiguous_bytes()
            .map_err(|e| format!("webp contiguous: {e}"))?
            .into_owned();
        Ok(vec![DecodedFrame { w, h, rgba }])
    } else if bytes.starts_with(&[0xFF, 0x0A])
        || bytes.starts_with(&[0x00, 0x00, 0x00, 0x0C, b'J', b'X', b'L', b' '])
    {
        let out = zenjxl::decode(bytes, None, &[ZenPixelFormat::RGBA8_SRGB])
            .map_err(|e| format!("zenjxl decode: {e}"))?;
        Ok(vec![pixelbuf_to_decoded_frame(out.pixels, "zenjxl")?])
    } else if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        let buf = zenavif::decode(bytes).map_err(|e| format!("zenavif decode: {e}"))?;
        Ok(vec![pixelbuf_to_decoded_frame(buf, "zenavif")?])
    } else {
        let prefix = &bytes[..bytes.len().min(12)];
        Err(format!("unrecognized output format (len={}, prefix={prefix:02X?})", bytes.len()))
    }
}

/// Canonicalize a frame's RGBA bytes by zeroing invisible RGB where `alpha == 0`.
pub fn canonicalize_rgba(frame: &DecodedFrame) -> Vec<u8> {
    let mut out = frame.rgba.clone();
    for px in out.as_chunks_mut::<4>().0 {
        if px[3] == 0 {
            px[0..3].fill(0);
        }
    }
    out
}

/// Canonical `xxh3:<32-hex>` ID over `(w, h, rgba)` with RGB zeroed where `alpha == 0`,
/// formatted for `zensim_regress::ChecksumManager`.
pub fn canonical_frame_hash(frame: &DecodedFrame) -> String {
    let mut buf = Vec::with_capacity(8 + frame.rgba.len());
    buf.extend_from_slice(&frame.w.to_le_bytes());
    buf.extend_from_slice(&frame.h.to_le_bytes());
    for px in frame.rgba.as_chunks::<4>().0 {
        if px[3] == 0 {
            buf.extend_from_slice(&[0u8, 0, 0, 0]);
        } else {
            buf.extend_from_slice(px);
        }
    }
    format!("xxh3:{:032x}", zenhash::xxh3_128(&buf))
}

/// Compute SSIMULACRA2 (`fast-ssim2`) between two decoded RGBA8 frames (canonicalizing
/// invisible RGB under `alpha == 0`). Returns `100.0` for exact matches and `0.0` on
/// mismatched dimensions.
pub fn compute_frame_ssim2(reference: &DecodedFrame, distorted: &DecodedFrame) -> f64 {
    if (reference.w, reference.h) != (distorted.w, distorted.h) {
        return 0.0;
    }
    let ref_norm = canonicalize_rgba(reference);
    let dist_norm = canonicalize_rgba(distorted);
    if ref_norm == dist_norm {
        return 100.0;
    }
    compute_ssim2_normalized(&ref_norm, &dist_norm, reference.w, reference.h)
}

fn compute_ssim2_normalized(ref_norm: &[u8], dist_norm: &[u8], w: u32, h: u32) -> f64 {
    let stride = (w as usize) * 4;
    let Ok(ref_view) = PixelView::new(ref_norm, w, h, stride, ZenPixelFormat::RGBA8_SRGB) else {
        return 0.0;
    };
    let Ok(dist_view) = PixelView::new(dist_norm, w, h, stride, ZenPixelFormat::RGBA8_SRGB) else {
        return 0.0;
    };
    fast_ssim2::compute_ssimulacra2(&ref_view, &dist_view).unwrap_or(0.0)
}

/// Compare two decoded frames (ignoring invisible RGB under `alpha == 0` when both are transparent).
pub fn compare_frames(expected: &DecodedFrame, actual: &DecodedFrame) -> FrameDiff {
    if (expected.w, expected.h) != (actual.w, actual.h) {
        return FrameDiff {
            dims_match: false,
            max_ch_delta: [255; 4],
            max_delta: 255,
            max_vis_delta: 255,
            differing_pixels: (expected.w * expected.h).max(actual.w * actual.h) as usize,
            total_pixels: (expected.w * expected.h) as usize,
            zero_alpha_rgb_diffs: 0,
            zensim_score: 0.0,
            ssim2_score: 0.0,
        };
    }

    let w = expected.w as usize;
    let h = expected.h as usize;
    let mut max_ch = [0u8; 4];
    let mut max_vis = 0u8;
    let mut differing = 0usize;
    let mut zero_alpha_rgb_diffs = 0usize;

    // Canonicalize alpha==0 RGB to 0 for fair zensim & ssim2 comparison too
    let mut exp_norm = expected.rgba.clone();
    let mut act_norm = actual.rgba.clone();
    for (ep, ap) in
        exp_norm.as_chunks_mut::<4>().0.iter_mut().zip(act_norm.as_chunks_mut::<4>().0.iter_mut())
    {
        if ep[3] == 0 && ap[3] == 0 {
            if ep[0..3] != ap[0..3] {
                zero_alpha_rgb_diffs += 1;
            }
            ep[0..3].fill(0);
            ap[0..3].fill(0);
            continue;
        }
        let mut diff = false;
        for c in 0..4 {
            let d = ep[c].abs_diff(ap[c]);
            if d > 0 {
                diff = true;
            }
            if d > max_ch[c] {
                max_ch[c] = d;
            }
        }
        let ea = u16::from(ep[3]);
        let aa = u16::from(ap[3]);
        let da = ep[3].abs_diff(ap[3]);
        if da > max_vis {
            max_vis = da;
        }
        for c in 0..3 {
            let ep_pm = (u16::from(ep[c]) * ea + 127) / 255;
            let ap_pm = (u16::from(ap[c]) * aa + 127) / 255;
            let vis_d = ep_pm.abs_diff(ap_pm) as u8;
            if vis_d > max_vis {
                max_vis = vis_d;
            }
        }
        if diff {
            differing += 1;
        }
    }

    let max_delta = *max_ch.iter().max().unwrap_or(&0);
    let zensim_score = if differing == 0 {
        100.0
    } else if w >= 8 && h >= 8 {
        let z = Zensim::new(ZensimProfile::latest());
        let stride = w * 4;
        let exp_src = StridedBytes::try_new(&exp_norm, w, h, stride, ZPixelFormat::Srgb8Rgba)
            .expect("expected StridedBytes");
        let act_src = StridedBytes::try_new(&act_norm, w, h, stride, ZPixelFormat::Srgb8Rgba)
            .expect("actual StridedBytes");
        z.compute(&exp_src, &act_src).expect("zensim compute").score()
    } else {
        (100.0 - f64::from(max_delta) * 100.0 / 255.0).max(0.0)
    };
    let ssim2_score = if differing == 0 {
        100.0
    } else {
        compute_ssim2_normalized(&exp_norm, &act_norm, expected.w, expected.h)
    };

    FrameDiff {
        dims_match: true,
        max_ch_delta: max_ch,
        max_delta,
        max_vis_delta: max_vis,
        differing_pixels: differing,
        total_pixels: w * h,
        zero_alpha_rgb_diffs,
        zensim_score,
        ssim2_score,
    }
}

// ============================================================================
// GraphCase definition and 6-layer corpus builder
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaseCategory {
    /// Non-resampling exact pixel/compositing/layout operations.
    ExactPixels,
    /// Resampling + compositing (`DrawImageExact`, `Resample2D`, `Watermark`, `RoundImageCorners`).
    ResampleComposite,
    /// Imageflow Server `CommandString` (RIAPI ir4) pipelines.
    ServerCommandString,
    /// Multi-branch DAG topology, fan-out ownership, pyramids, diamonds.
    DagOwnership,
    /// Seeded deterministic random DAGs & CommandString pipelines.
    RandomDag,
    /// Comprehensive encoder preset/parameter × input matrix (Layer 6).
    EncoderMatrix,
    /// Invalid graphs expected to fail cleanly with non-200 HTTP status.
    ExpectedError,
}

#[derive(Clone, Debug)]
pub struct GraphCase {
    pub name: String,
    pub category: CaseCategory,
    pub inputs: Vec<(i32, FixtureId)>,
    pub output_ids: Vec<i32>,
    pub framewise: Framewise,
    /// True if lossless PNG/GIF outputs should match `CaptureBitmapKey` raw pixels (single-output, non-CommandString, non-lossy).
    pub supports_raw_capture: bool,
}

impl GraphCase {
    pub fn execute_request_json(&self) -> Vec<u8> {
        let req = Execute001 {
            job_options: None,
            graph_recording: None,
            security: None,
            framewise: self.framewise.clone(),
        };
        serde_json::to_vec(&req).expect("serialize Execute001")
    }

    /// Expected non-200 HTTP status for `CaseCategory::ExpectedError` cases.
    pub fn expected_http_status(&self) -> Option<i64> {
        if self.category != CaseCategory::ExpectedError {
            return None;
        }
        if self.name == "l3_err_draw_image_missing_canvas" {
            Some(500)
        } else {
            Some(400)
        }
    }

    /// Encoder family bucket for Layer 6 (`CaseCategory::EncoderMatrix`) reporting.
    pub fn encoder_family(&self) -> Option<&'static str> {
        if self.category != CaseCategory::EncoderMatrix {
            return None;
        }
        let n = self.name.as_str();
        if n.starts_with("l6_libjpeg_turbo_") {
            Some("libjpeg_turbo")
        } else if n.starts_with("l6_mozjpeg_") {
            Some("mozjpeg")
        } else if n.starts_with("l6_libpng_") {
            Some("libpng")
        } else if n.starts_with("l6_lodepng_") {
            Some("lodepng")
        } else if n.starts_with("l6_pngquant_") {
            Some("pngquant")
        } else if n.starts_with("l6_webp_lossy_") {
            Some("webp_lossy")
        } else if n.starts_with("l6_webp_lossless_") {
            Some("webp_lossless")
        } else if n.starts_with("l6_gif_") {
            Some("gif")
        } else if n.starts_with("l6_format_jpeg_") {
            Some("format_jpeg")
        } else if n.starts_with("l6_format_png_") {
            Some("format_png")
        } else if n.starts_with("l6_format_webp_") {
            Some("format_webp")
        } else if n.starts_with("l6_format_gif_") {
            Some("format_gif")
        } else if n.starts_with("l6_format_avif_") {
            Some("format_avif")
        } else if n.starts_with("l6_format_jxl_") {
            Some("format_jxl")
        } else if n.starts_with("l6_format_keep_") {
            Some("format_keep")
        } else if n.starts_with("l6_auto_") {
            Some("auto")
        } else if n.starts_with("l6_cmd_") {
            Some("cmd_encoder")
        } else {
            Some("other")
        }
    }

    /// True if a Layer 6 encoder case is strictly lossless (no alpha stripping, no matte).
    pub fn is_lossless_encoder(&self) -> bool {
        if self.category != CaseCategory::EncoderMatrix {
            return false;
        }
        let n = self.name.as_str();
        n.starts_with("l6_libpng_")
            || n.starts_with("l6_lodepng_")
            || n.starts_with("l6_webp_lossless_")
            || n.starts_with("l6_format_png_lossless_true_")
            || n.starts_with("l6_format_png_libpng_")
            || n.starts_with("l6_format_png_lodepng_")
            || n.starts_with("l6_format_webp_lossless_true_")
            || n.starts_with("l6_format_webp_lossless_hint_")
            || n.starts_with("l6_format_avif_lossless_")
            || n.starts_with("l6_format_jxl_lossless_")
            || n.starts_with("l6_cmd_png_lossless_")
            || n.starts_with("l6_cmd_png_libpng_")
            || n.starts_with("l6_cmd_webp_lossless_")
            || n.starts_with("l6_cmd_jxl_lossless_")
    }

    /// True for formats added in HEAD that pinned v2.3.1-rc01 / v2.2.0-rc01 did not ship encoders for.
    pub fn is_head_only_format(&self) -> bool {
        self.name.contains("_avif_") || self.name.contains("_jxl_")
    }
}

fn png32_preset() -> EncoderPreset {
    EncoderPreset::Libpng {
        depth: Some(PngBitDepth::Png32),
        matte: None,
        zlib_compression: Some(1),
    }
}

fn lodepng_fast() -> EncoderPreset {
    EncoderPreset::Lodepng { maximum_deflate: Some(false) }
}

fn hex_color(hex: &str) -> Color {
    Color::Srgb(ColorSrgb::Hex(hex.to_owned()))
}

fn hints_basic(
    colorspace: Option<ScalingFloatspace>,
    bg: Option<Color>,
    resample_when: Option<ResampleWhen>,
    sharpen: Option<f32>,
    sharpen_when: Option<SharpenWhen>,
) -> Option<ResampleHints> {
    Some(ResampleHints {
        sharpen_percent: sharpen,
        down_filter: Some(Filter::Robidoux),
        up_filter: Some(Filter::Ginseng),
        scaling_colorspace: colorspace,
        background_color: bg,
        resample_when,
        sharpen_when,
    })
}

fn graph_from(nodes_list: Vec<(i32, Node)>, edges: Vec<(i32, i32, EdgeKind)>) -> Framewise {
    let mut nodes = HashMap::new();
    for (id, node) in nodes_list {
        nodes.insert(id.to_string(), node);
    }
    let edges = edges.into_iter().map(|(from, to, kind)| Edge { from, to, kind }).collect();
    Framewise::Graph(Graph { nodes, edges })
}

pub fn build_graph_core_cases() -> Vec<GraphCase> {
    let mut cases = Vec::with_capacity(260);
    build_layer1_compositing_matrix(&mut cases);
    build_layer2_server_command_strings(&mut cases);
    build_layer3_dag_topology_and_errors(&mut cases);
    build_layer5_nonsensical_and_graph_stress(&mut cases);
    cases
}

pub fn build_graph_random_cases() -> Vec<GraphCase> {
    let mut cases = Vec::with_capacity(210);
    build_layer4_random_dags(&mut cases);
    cases
}

pub fn build_encoder_matrix_cases() -> Vec<GraphCase> {
    let mut cases = Vec::with_capacity(220);
    build_layer6_encoder_params_x_inputs(&mut cases);
    cases
}

pub fn build_all_cases() -> Vec<GraphCase> {
    let mut cases = Vec::with_capacity(700);
    build_layer1_compositing_matrix(&mut cases);
    build_layer2_server_command_strings(&mut cases);
    build_layer3_dag_topology_and_errors(&mut cases);
    build_layer4_random_dags(&mut cases);
    build_layer5_nonsensical_and_graph_stress(&mut cases);
    build_layer6_encoder_params_x_inputs(&mut cases);
    cases
}

/// An algebraic equivalence assertion: `complex_case` (a nonsensical, redundant,
/// self-cancelling, or dead-branch graph) MUST produce 0-LSB identical RGBA pixels
/// to its simplified `canonical_case`.
#[derive(Debug, Clone, Copy)]
pub struct EquivalencePair {
    pub name: &'static str,
    pub complex_case: &'static str,
    pub canonical_case: &'static str,
}

pub fn build_equivalence_pairs() -> Vec<EquivalencePair> {
    vec![
        // Self-cancelling geometric & EXIF orientation identities
        EquivalencePair {
            name: "flip_h_twice == identity",
            complex_case: "l5_cancel_flip_h_twice",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "flip_v_twice == identity",
            complex_case: "l5_cancel_flip_v_twice",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "flip_h + flip_v + rot180 == identity",
            complex_case: "l5_cancel_flip_hv_rot180",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "rot90 + rot270 == identity",
            complex_case: "l5_cancel_rot90_rot270",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "rot90 x4 == identity",
            complex_case: "l5_cancel_rot90_x4",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "rot180 x2 == identity",
            complex_case: "l5_cancel_rot180_twice",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "transpose x2 == identity",
            complex_case: "l5_cancel_transpose_twice",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "apply_orientation(7) x2 == identity",
            complex_case: "l5_cancel_apply_orient_involution_7",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "apply_orientation(6) + apply_orientation(8) == identity",
            complex_case: "l5_cancel_apply_orient_6_then_8",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "apply_orientation(5) x2 == identity",
            complex_case: "l5_cancel_apply_orient_5_then_5",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "apply_orientation(0,1,9,-1) collapse == identity",
            complex_case: "l5_cancel_apply_orient_all_noops",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "dihedral soup == identity",
            complex_case: "l5_cancel_dihedral_soup",
            canonical_case: "l5_ref_alpha_identity",
        },
        // Redundant / no-op collapse cascades
        EquivalencePair {
            name: "invert x2 == identity",
            complex_case: "l5_noop_invert_twice",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "identity color matrix x3 == identity",
            complex_case: "l5_noop_identity_color_matrix_x3",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "zero color filters == identity",
            complex_case: "l5_noop_zero_color_filters",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "round_corners(0%, 0px) == identity",
            complex_case: "l5_noop_round_corners_zero_radius",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "expand_canvas(0,0,0,0) x3 == identity",
            complex_case: "l5_noop_expand_zero_x3",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "full crop/region/region_percent chain == identity",
            complex_case: "l5_noop_full_crop_and_region_chain",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "5x no-op resample2d cascade == identity",
            complex_case: "l5_noop_resample_cascade_x5",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "no-op constrain(Within,LargerThan,WithinCrop,WithinPad) == identity",
            complex_case: "l5_noop_constrain_within_and_larger_than",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "4x degenerate skipped watermarks == identity",
            complex_case: "l5_noop_degenerate_watermarks_cascade",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "double enable_transparency on jpeg == jpeg identity",
            complex_case: "l5_noop_double_enable_transparency_on_jpeg",
            canonical_case: "l5_ref_jpeg_identity",
        },
        // Overwritten, dead-upstream, and disconnected-subgraph collapses
        EquivalencePair {
            name: "positive OOB region severs upstream == solid magenta canvas",
            complex_case: "l5_dead_region_positive_oob_disconnects_chain",
            canonical_case: "l5_ref_canvas_magenta_21x15",
        },
        EquivalencePair {
            name: "negative OOB region severs upstream == solid teal canvas",
            complex_case: "l5_dead_region_negative_oob_disconnects_chain",
            canonical_case: "l5_ref_canvas_teal_20x17",
        },
        EquivalencePair {
            name: "full FillRect overwrites upstream == solid slate canvas",
            complex_case: "l5_dead_overwritten_by_full_fill_rect",
            canonical_case: "l5_ref_canvas_slate_25x19",
        },
        EquivalencePair {
            name: "full CopyRectToCanvas overwrites canvas == alpha identity",
            complex_case: "l5_dead_overwritten_by_copy_rect_full",
            canonical_case: "l5_ref_alpha_identity",
        },
        EquivalencePair {
            name: "opaque DrawImageExact(Overwrite) overwrites canvas + FillRect",
            complex_case: "l5_dead_overwritten_by_draw_image_exact_opaque",
            canonical_case: "l5_ref_draw_exact_opaque_clean",
        },
        EquivalencePair {
            name: "unreferenced dead leaf branch == rot90 ref",
            complex_case: "l5_dead_unreferenced_leaf_branch",
            canonical_case: "l5_ref_alpha_rot90",
        },
        EquivalencePair {
            name: "disconnected canvas island == fliph ref",
            complex_case: "l5_dead_disconnected_canvas_island",
            canonical_case: "l5_ref_alpha_fliph",
        },
        EquivalencePair {
            name: "multiple unused decodes == alpha identity",
            complex_case: "l5_dead_multiple_unused_decodes",
            canonical_case: "l5_ref_alpha_identity",
        },
        // Multi-pass InvalidateGraph equivalences
        EquivalencePair {
            name: "trim -> expand white -> trim again == trim core",
            complex_case: "l5_multipass_trim_expand_white_trim_again",
            canonical_case: "l5_ref_trim_core",
        },
        EquivalencePair {
            name: "empty CommandString -> Encode == alpha identity",
            complex_case: "l5_multipass_command_string_empty_then_encode",
            canonical_case: "l5_ref_alpha_identity",
        },
    ]
}

// ============================================================================
// Layer 1: Exhaustive BitmapCompositing & DrawImageExact state-transition matrix
// ============================================================================

fn build_layer1_compositing_matrix(out: &mut Vec<GraphCase>) {
    // 1A. CreateCanvas origin × format × blend × coverage × colorspace × input alpha
    let canvas_origins: [(&str, Color); 3] = [
        ("transparent", Color::Transparent),
        ("opaque_magenta", hex_color("FF00FFFF")),
        ("semialpha_teal", hex_color("10C0A080")),
    ];
    let canvas_fmts: [(&str, PixelFormat); 2] =
        [("bgr32", PixelFormat::Bgr32), ("bgra32", PixelFormat::Bgra32)];
    let blends: [(&str, Option<CompositingMode>); 3] = [
        ("default", None),
        ("compose", Some(CompositingMode::Compose)),
        ("overwrite", Some(CompositingMode::Overwrite)),
    ];
    let coverages: [(&str, u32, u32, u32, u32); 2] =
        [("full", 0, 0, 31, 21), ("subrect", 5, 3, 21, 15)];

    for (orig_name, orig_color) in &canvas_origins {
        for (fmt_name, fmt) in &canvas_fmts {
            // Skip Transparent + Bgr32? No! Test it too — that's an explicit edge case.
            for (blend_name, blend) in &blends {
                for &(cov_name, x, y, w, h) in &coverages {
                    // Use alpha_stress_dirty_rgb as overlay for all, plus opaque JPEG on key combos
                    let name = format!(
                        "l1_draw_canvas_{orig_name}_{fmt_name}_{blend_name}_{cov_name}_alpha_in"
                    );
                    out.push(GraphCase {
                        name,
                        category: CaseCategory::ResampleComposite,
                        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
                        output_ids: vec![1],
                        framewise: graph_from(
                            vec![
                                (0, Node::Decode { io_id: 0, commands: None }),
                                (
                                    1,
                                    Node::CreateCanvas {
                                        format: *fmt,
                                        w: 31,
                                        h: 21,
                                        color: orig_color.clone(),
                                    },
                                ),
                                (
                                    2,
                                    Node::DrawImageExact {
                                        x,
                                        y,
                                        w,
                                        h,
                                        blend: *blend,
                                        hints: hints_basic(
                                            Some(ScalingFloatspace::Linear),
                                            None,
                                            None,
                                            None,
                                            None,
                                        ),
                                    },
                                ),
                                (3, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                            ],
                            vec![
                                (0, 2, EdgeKind::Input),
                                (1, 2, EdgeKind::Canvas),
                                (2, 3, EdgeKind::Input),
                            ],
                        ),
                        supports_raw_capture: true,
                    });
                }
            }
        }
    }

    // 1B. Opaque JPEG (Bgr32) input onto Transparent/Opaque/SemiAlpha Bgra32/Bgr32 canvas + Linear vs Srgb
    for (orig_name, orig_color) in &canvas_origins {
        for (cs_name, cs) in
            [("linear", ScalingFloatspace::Linear), ("srgb", ScalingFloatspace::Srgb)]
        {
            out.push(GraphCase {
                name: format!("l1_draw_jpeg_onto_{orig_name}_{cs_name}"),
                category: CaseCategory::ResampleComposite,
                inputs: vec![(0, FixtureId::QuadRgbOpaqueJpg)],
                output_ids: vec![1],
                framewise: graph_from(
                    vec![
                        (0, Node::Decode { io_id: 0, commands: None }),
                        (
                            1,
                            Node::CreateCanvas {
                                format: PixelFormat::Bgra32,
                                w: 25,
                                h: 17,
                                color: orig_color.clone(),
                            },
                        ),
                        (
                            2,
                            Node::DrawImageExact {
                                x: 3,
                                y: 2,
                                w: 19,
                                h: 13,
                                blend: Some(CompositingMode::Compose),
                                hints: hints_basic(Some(cs), None, None, None, None),
                            },
                        ),
                        (3, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                    ],
                    vec![
                        (0, 2, EdgeKind::Input),
                        (1, 2, EdgeKind::Canvas),
                        (2, 3, EdgeKind::Input),
                    ],
                ),
                supports_raw_capture: true,
            });
        }
    }

    // 1C. Linear vs sRGB checkerboard downscale & alpha-on-alpha Porter-Duff grid
    for (cs_name, cs) in [("linear", ScalingFloatspace::Linear), ("srgb", ScalingFloatspace::Srgb)]
    {
        out.push(GraphCase {
            name: format!("l1_checker_downscale_{cs_name}"),
            category: CaseCategory::ResampleComposite,
            inputs: vec![(0, FixtureId::CheckerLinearSrgbPng)],
            output_ids: vec![1],
            framewise: Framewise::Steps(vec![
                Node::Decode { io_id: 0, commands: None },
                Node::Resample2D {
                    w: 16,
                    h: 16,
                    hints: hints_basic(Some(cs), None, Some(ResampleWhen::Always), None, None),
                },
                Node::Encode { io_id: 1, preset: png32_preset() },
            ]),
            supports_raw_capture: true,
        });

        for (blend_name, blend) in
            [("compose", CompositingMode::Compose), ("overwrite", CompositingMode::Overwrite)]
        {
            out.push(GraphCase {
                name: format!("l1_alpha_on_alpha_grid_{cs_name}_{blend_name}"),
                category: CaseCategory::ResampleComposite,
                inputs: vec![
                    (0, FixtureId::AlphaOverlayPerpPng),
                    (1, FixtureId::AlphaStressDirtyRgbPng),
                ],
                output_ids: vec![2],
                framewise: graph_from(
                    vec![
                        (0, Node::Decode { io_id: 0, commands: None }),
                        (1, Node::Decode { io_id: 1, commands: None }),
                        (
                            2,
                            Node::DrawImageExact {
                                x: 4,
                                y: 2,
                                w: 29,
                                h: 19,
                                blend: Some(blend),
                                hints: hints_basic(Some(cs), None, None, None, None),
                            },
                        ),
                        (3, Node::Encode { io_id: 2, preset: lodepng_fast() }),
                    ],
                    vec![
                        (0, 2, EdgeKind::Input),
                        (1, 2, EdgeKind::Canvas),
                        (2, 3, EdgeKind::Input),
                    ],
                ),
                supports_raw_capture: true,
            });
        }
    }

    // 1D. Mutated-canvas state transitions (every node that currently flips BitmapCompositing -> BlendWithSelf)
    //     CreateCanvas(OpaqueMagenta) -> <mutator> -> DrawImageExact(alpha overlay, Compose & Overwrite)
    let mutators: Vec<(&str, Node)> = vec![
        (
            "after_fill_rect",
            Node::FillRect { x1: 2, y1: 2, x2: 18, y2: 14, color: hex_color("00FF00CC") },
        ),
        (
            "after_round_corners",
            Node::RoundImageCorners {
                radius: RoundCornersMode::Percentage(30.0),
                background_color: Color::Transparent,
            },
        ),
        ("after_color_alpha", Node::ColorFilterSrgb(ColorFilterSrgb::Alpha(0.5))),
        (
            "after_color_matrix",
            Node::ColorMatrixSrgb {
                matrix: [
                    [0.8, 0.2, 0.0, 0.0, 0.0],
                    [0.0, 0.9, 0.1, 0.0, 0.0],
                    [0.1, 0.0, 0.8, 0.0, 0.0],
                    [0.0, 0.0, 0.0, 0.7, 0.0],
                    [0.0, 0.0, 0.0, 0.0, 1.0],
                ],
            },
        ),
    ];

    for (mut_name, mut_node) in mutators {
        for (blend_name, blend) in
            [("compose", CompositingMode::Compose), ("overwrite", CompositingMode::Overwrite)]
        {
            out.push(GraphCase {
                name: format!("l1_state_{mut_name}_then_draw_{blend_name}"),
                category: CaseCategory::ResampleComposite,
                inputs: vec![(0, FixtureId::AlphaOverlayPerpPng)],
                output_ids: vec![1],
                framewise: graph_from(
                    vec![
                        (0, Node::Decode { io_id: 0, commands: None }),
                        (
                            1,
                            Node::CreateCanvas {
                                format: PixelFormat::Bgra32,
                                w: 33,
                                h: 23,
                                color: hex_color("FF00FFFF"),
                            },
                        ),
                        (2, mut_node.clone()),
                        (
                            3,
                            Node::DrawImageExact {
                                x: 4,
                                y: 3,
                                w: 23,
                                h: 15,
                                blend: Some(blend),
                                hints: hints_basic(
                                    Some(ScalingFloatspace::Linear),
                                    None,
                                    None,
                                    None,
                                    None,
                                ),
                            },
                        ),
                        (4, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                    ],
                    vec![
                        (1, 2, EdgeKind::Input),
                        (0, 3, EdgeKind::Input),
                        (2, 3, EdgeKind::Canvas),
                        (3, 4, EdgeKind::Input),
                    ],
                ),
                supports_raw_capture: true,
            });
        }
    }

    // CreateCanvas -> CopyRectToCanvas -> DrawImageExact
    out.push(GraphCase {
        name: "l1_state_after_copy_rect_then_draw_compose".to_owned(),
        category: CaseCategory::ResampleComposite,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng), (1, FixtureId::AlphaOverlayPerpPng)],
        output_ids: vec![2],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::Decode { io_id: 1, commands: None }),
                (
                    2,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 35,
                        h: 25,
                        color: hex_color("FF00FFFF"),
                    },
                ),
                (3, Node::CopyRectToCanvas { from_x: 2, from_y: 1, w: 20, h: 14, x: 3, y: 2 }),
                (
                    4,
                    Node::DrawImageExact {
                        x: 6,
                        y: 4,
                        w: 23,
                        h: 17,
                        blend: Some(CompositingMode::Compose),
                        hints: hints_basic(Some(ScalingFloatspace::Linear), None, None, None, None),
                    },
                ),
                (5, Node::Encode { io_id: 2, preset: lodepng_fast() }),
            ],
            vec![
                (0, 3, EdgeKind::Input),
                (2, 3, EdgeKind::Canvas),
                (1, 4, EdgeKind::Input),
                (3, 4, EdgeKind::Canvas),
                (4, 5, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: true,
    });

    // Chained double DrawImageExact onto CreateCanvas (first triggers BlendWithMatte, second MUST BlendWithSelf!)
    for (first_bg_name, first_bg) in
        [("opaque_magenta", hex_color("FF00FFFF")), ("transparent", Color::Transparent)]
    {
        out.push(GraphCase {
            name: format!("l1_state_double_draw_on_{first_bg_name}"),
            category: CaseCategory::ResampleComposite,
            inputs: vec![
                (0, FixtureId::AlphaStressDirtyRgbPng),
                (1, FixtureId::AlphaOverlayPerpPng),
            ],
            output_ids: vec![2],
            framewise: graph_from(
                vec![
                    (0, Node::Decode { io_id: 0, commands: None }),
                    (1, Node::Decode { io_id: 1, commands: None }),
                    (
                        2,
                        Node::CreateCanvas {
                            format: PixelFormat::Bgra32,
                            w: 37,
                            h: 23,
                            color: first_bg,
                        },
                    ),
                    (
                        3,
                        Node::DrawImageExact {
                            x: 0,
                            y: 0,
                            w: 37,
                            h: 23,
                            blend: Some(CompositingMode::Compose),
                            hints: None,
                        },
                    ),
                    (
                        4,
                        Node::DrawImageExact {
                            x: 4,
                            y: 2,
                            w: 25,
                            h: 17,
                            blend: Some(CompositingMode::Compose),
                            hints: None,
                        },
                    ),
                    (5, Node::Encode { io_id: 2, preset: lodepng_fast() }),
                ],
                vec![
                    (0, 3, EdgeKind::Input),
                    (2, 3, EdgeKind::Canvas),
                    (1, 4, EdgeKind::Input),
                    (3, 4, EdgeKind::Canvas),
                    (4, 5, EdgeKind::Input),
                ],
            ),
            supports_raw_capture: true,
        });
    }

    // 1E. Resample2D ResampleWhen + matte + sharpen + downscale/upscale
    type ResampleCaseSpec =
        (&'static str, FixtureId, u32, u32, Option<ResampleHints>, CaseCategory);
    let resample_cases: Vec<ResampleCaseSpec> = vec![
        (
            "l1_resample_same_size_noop",
            FixtureId::AlphaStressDirtyRgbPng,
            37,
            23,
            hints_basic(None, None, Some(ResampleWhen::SizeDiffers), None, None),
            CaseCategory::ExactPixels,
        ),
        (
            "l1_resample_same_size_with_opaque_matte",
            FixtureId::AlphaStressDirtyRgbPng,
            37,
            23,
            hints_basic(
                Some(ScalingFloatspace::Linear),
                Some(hex_color("3060C0FF")),
                Some(ResampleWhen::SizeDiffers),
                None,
                None,
            ),
            CaseCategory::ResampleComposite,
        ),
        (
            "l1_resample_same_size_with_semialpha_matte",
            FixtureId::AlphaStressDirtyRgbPng,
            37,
            23,
            hints_basic(
                Some(ScalingFloatspace::Linear),
                Some(hex_color("3060C080")),
                Some(ResampleWhen::Always),
                None,
                None,
            ),
            CaseCategory::ResampleComposite,
        ),
        (
            "l1_resample_same_size_sharpen_always",
            FixtureId::QuadRgbOpaquePng,
            37,
            23,
            hints_basic(
                Some(ScalingFloatspace::Linear),
                None,
                Some(ResampleWhen::SizeDiffersOrSharpeningRequested),
                Some(20.0),
                Some(SharpenWhen::Always),
            ),
            CaseCategory::ResampleComposite,
        ),
        (
            "l1_resample_downscale_dirty_alpha_transparent_bg",
            FixtureId::AlphaStressDirtyRgbPng,
            19,
            13,
            hints_basic(
                Some(ScalingFloatspace::Linear),
                Some(Color::Transparent),
                Some(ResampleWhen::Always),
                None,
                None,
            ),
            CaseCategory::ResampleComposite,
        ),
        (
            "l1_resample_downscale_dirty_alpha_opaque_bg",
            FixtureId::AlphaStressDirtyRgbPng,
            19,
            13,
            hints_basic(
                Some(ScalingFloatspace::Linear),
                Some(hex_color("FF8010FF")),
                Some(ResampleWhen::Always),
                None,
                None,
            ),
            CaseCategory::ResampleComposite,
        ),
        (
            "l1_resample_upscale_dirty_alpha",
            FixtureId::AlphaOverlayPerpPng,
            45,
            31,
            hints_basic(
                Some(ScalingFloatspace::Linear),
                Some(Color::Transparent),
                Some(ResampleWhen::Always),
                None,
                None,
            ),
            CaseCategory::ResampleComposite,
        ),
        (
            "l1_resample_jpeg_downscale_sharpen",
            FixtureId::QuadRgbOpaqueJpg,
            21,
            13,
            hints_basic(
                Some(ScalingFloatspace::Linear),
                None,
                Some(ResampleWhen::Always),
                Some(15.0),
                Some(SharpenWhen::Downscaling),
            ),
            CaseCategory::ResampleComposite,
        ),
    ];

    for (name, fix, w, h, hints, cat) in resample_cases {
        out.push(GraphCase {
            name: name.to_owned(),
            category: cat,
            inputs: vec![(0, fix)],
            output_ids: vec![1],
            framewise: Framewise::Steps(vec![
                Node::Decode { io_id: 0, commands: None },
                Node::Resample2D { w, h, hints },
                Node::Encode { io_id: 1, preset: lodepng_fast() },
            ]),
            supports_raw_capture: true,
        });
    }

    // 1F. ExpandCanvas (opaque Bgr32 & alpha Bgra32 × transparent/opaque/semialpha border)
    for (fix_name, fix) in [
        ("jpeg_bgr32", FixtureId::QuadRgbOpaqueJpg),
        ("png_bgra32", FixtureId::AlphaStressDirtyRgbPng),
    ] {
        for (c_name, color) in [
            ("transparent", Color::Transparent),
            ("opaque_gold", hex_color("FFD020FF")),
            ("semialpha_cyan", hex_color("20E0FF80")),
        ] {
            out.push(GraphCase {
                name: format!("l1_expand_canvas_{fix_name}_{c_name}"),
                category: CaseCategory::ExactPixels,
                inputs: vec![(0, fix)],
                output_ids: vec![1],
                framewise: Framewise::Steps(vec![
                    Node::Decode { io_id: 0, commands: None },
                    Node::ExpandCanvas { left: 3, top: 2, right: 5, bottom: 4, color },
                    Node::Encode { io_id: 1, preset: lodepng_fast() },
                ]),
                supports_raw_capture: true,
            });
        }
    }

    // 1G. Pure exact-pixel ops: CreateCanvas only, FillRect, CopyRectToCanvas, Crop, Flip/Rotate/Transpose, ColorFilters
    out.push(GraphCase {
        name: "l1_exact_create_canvas_semialpha_only".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::CreateCanvas {
                format: PixelFormat::Bgra32,
                w: 23,
                h: 17,
                color: hex_color("12AB3499"),
            },
            Node::Encode { io_id: 1, preset: png32_preset() },
        ]),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l1_exact_canvas_fill_rects_and_crop".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::CreateCanvas {
                format: PixelFormat::Bgra32,
                w: 27,
                h: 19,
                color: hex_color("102030FF"),
            },
            Node::FillRect { x1: 2, y1: 1, x2: 15, y2: 10, color: hex_color("FF0000FF") },
            Node::FillRect { x1: 8, y1: 5, x2: 24, y2: 17, color: hex_color("00FF0080") },
            Node::Crop { x1: 1, y1: 1, x2: 25, y2: 18 },
            Node::Encode { io_id: 1, preset: png32_preset() },
        ]),
        supports_raw_capture: true,
    });

    for (op_name, node) in [
        ("flip_h", Node::FlipH),
        ("flip_v", Node::FlipV),
        ("rotate_90", Node::Rotate90),
        ("rotate_180", Node::Rotate180),
        ("rotate_270", Node::Rotate270),
        ("transpose", Node::Transpose),
        ("invert", Node::ColorFilterSrgb(ColorFilterSrgb::Invert)),
        ("sepia", Node::ColorFilterSrgb(ColorFilterSrgb::Sepia)),
        ("gray_ntsc", Node::ColorFilterSrgb(ColorFilterSrgb::GrayscaleNtsc)),
        ("gray_bt709", Node::ColorFilterSrgb(ColorFilterSrgb::GrayscaleBt709)),
        ("gray_flat", Node::ColorFilterSrgb(ColorFilterSrgb::GrayscaleFlat)),
        ("gray_ry", Node::ColorFilterSrgb(ColorFilterSrgb::GrayscaleRy)),
        ("alpha_50", Node::ColorFilterSrgb(ColorFilterSrgb::Alpha(0.5))),
        ("brightness_25", Node::ColorFilterSrgb(ColorFilterSrgb::Brightness(0.25))),
        ("contrast_30", Node::ColorFilterSrgb(ColorFilterSrgb::Contrast(0.3))),
        ("saturation_neg50", Node::ColorFilterSrgb(ColorFilterSrgb::Saturation(-0.5))),
        ("white_balance", Node::WhiteBalanceHistogramAreaThresholdSrgb { threshold: Some(0.05) }),
        ("red_dot", Node::WatermarkRedDot),
    ] {
        out.push(GraphCase {
            name: format!("l1_exact_op_{op_name}"),
            category: CaseCategory::ExactPixels,
            inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
            output_ids: vec![1],
            framewise: Framewise::Steps(vec![
                Node::Decode { io_id: 0, commands: None },
                node,
                Node::Encode { io_id: 1, preset: lodepng_fast() },
            ]),
            supports_raw_capture: true,
        });
    }
}

// ============================================================================
// Layer 2: Imageflow Server CommandString (RIAPI ir4/layout.rs) matrix
// ============================================================================

fn build_layer2_server_command_strings(out: &mut Vec<GraphCase>) {
    let cmd_cases: Vec<(&str, FixtureId, &str)> = vec![
        // Sizing modes × bgcolor × anchor
        ("mode_max_alpha", FixtureId::AlphaStressDirtyRgbPng, "w=20&h=20&mode=max&format=png"),
        ("mode_pad_transparent", FixtureId::AlphaStressDirtyRgbPng, "w=24&h=24&mode=pad&format=png"),
        (
            "mode_pad_opaque_bg",
            FixtureId::AlphaStressDirtyRgbPng,
            "w=24&h=24&mode=pad&bgcolor=FF00FF&format=png",
        ),
        (
            "mode_pad_semialpha_bg",
            FixtureId::AlphaStressDirtyRgbPng,
            "w=24&h=24&mode=pad&bgcolor=10C0A080&format=png",
        ),
        (
            "mode_pad_anchor_topleft",
            FixtureId::QuadRgbOpaquePng,
            "w=30&h=30&mode=pad&anchor=topleft&bgcolor=224466&format=png",
        ),
        (
            "mode_pad_anchor_bottomright",
            FixtureId::QuadRgbOpaquePng,
            "w=30&h=30&mode=pad&anchor=bottomright&bgcolor=664422&format=png",
        ),
        ("mode_crop_center", FixtureId::QuadRgbOpaquePng, "w=20&h=20&mode=crop&format=png"),
        (
            "mode_crop_topleft",
            FixtureId::QuadRgbOpaquePng,
            "w=20&h=20&mode=crop&anchor=topleft&format=png",
        ),
        ("mode_stretch", FixtureId::AlphaStressDirtyRgbPng, "w=19&h=29&mode=stretch&format=png"),
        ("mode_carve", FixtureId::QuadRgbOpaquePng, "w=20&h=20&mode=carve&format=png"),
        // Trim whitespace (multi-pass FrameEstimate::InvalidateGraph)
        (
            "trim_basic",
            FixtureId::TrimWhitespaceAsymPng,
            "trim.threshold=20&format=png",
        ),
        (
            "trim_with_padding_and_pad_mode",
            FixtureId::TrimWhitespaceAsymPng,
            "trim.threshold=20&trim.percentpadding=5&w=25&h=25&mode=pad&bgcolor=00AAFF&format=png",
        ),
        // Source & post rotations and flips
        ("srotate_90_sflip_h", FixtureId::QuadRgbOpaquePng, "srotate=90&sflip=h&w=20&format=png"),
        ("srotate_180_sflip_v", FixtureId::QuadRgbOpaquePng, "srotate=180&sflip=v&w=20&format=png"),
        ("srotate_270_sflip_xy", FixtureId::QuadRgbOpaquePng, "srotate=270&sflip=xy&w=20&format=png"),
        ("rotate_90_flip_h", FixtureId::QuadRgbOpaquePng, "w=20&rotate=90&flip=h&format=png"),
        ("rotate_270_flip_v", FixtureId::QuadRgbOpaquePng, "w=20&rotate=270&flip=v&format=png"),
        // Manual crop & crop units
        ("crop_px", FixtureId::QuadRgbOpaquePng, "crop=3,2,30,19&format=png"),
        (
            "crop_units_and_resize",
            FixtureId::QuadRgbOpaquePng,
            "cropxunits=100&cropyunits=100&crop=10,15,85,90&w=20&h=15&mode=stretch&format=png",
        ),
        // Round corners (uniform & 4-quadrant, transparent & opaque bgcolor)
        (
            "roundcorners_uniform_transparent",
            FixtureId::QuadRgbOpaquePng,
            "w=28&h=20&mode=stretch&s.roundcorners=25&format=png",
        ),
        (
            "roundcorners_uniform_opaque_bg",
            FixtureId::AlphaStressDirtyRgbPng,
            "w=28&h=20&mode=stretch&s.roundcorners=25&bgcolor=FF00AA&format=png",
        ),
        (
            "roundcorners_4quad_custom",
            FixtureId::QuadRgbOpaquePng,
            "w=28&h=20&mode=stretch&s.roundcorners=10,30,50,0&bgcolor=002244&format=png",
        ),
        // Color filters & white balance
        ("filter_alpha", FixtureId::QuadRgbOpaquePng, "s.alpha=0.5&format=png"),
        ("filter_alpha_on_alpha", FixtureId::AlphaStressDirtyRgbPng, "s.alpha=0.5&format=png"),
        (
            "filter_bc_sat",
            FixtureId::QuadRgbOpaquePng,
            "s.brightness=0.15&s.contrast=0.25&s.saturation=-0.4&format=png",
        ),
        ("filter_sepia", FixtureId::QuadRgbOpaquePng, "s.sepia=true&format=png"),
        ("filter_gray_true", FixtureId::QuadRgbOpaquePng, "s.grayscale=true&format=png"),
        ("filter_gray_flat", FixtureId::QuadRgbOpaquePng, "s.grayscale=flat&format=png"),
        ("filter_gray_bt709", FixtureId::QuadRgbOpaquePng, "s.grayscale=bt709&format=png"),
        ("filter_gray_ry", FixtureId::QuadRgbOpaquePng, "s.grayscale=ry&format=png"),
        ("filter_balancewhite", FixtureId::QuadRgbOpaquePng, "a.balancewhite=true&format=png"),
        // Sharpening & colorspace flags
        (
            "sharpen_always_linear",
            FixtureId::CheckerLinearSrgbPng,
            "w=16&h=16&f.sharpen=15&f.sharpen_when=always&down.colorspace=linear&format=png",
        ),
        (
            "sharpen_down_srgb",
            FixtureId::CheckerLinearSrgbPng,
            "w=16&h=16&f.sharpen=15&f.sharpen_when=downscaling&down.colorspace=srgb&format=png",
        ),
        (
            "upscale_linear",
            FixtureId::AlphaOverlayPerpPng,
            "w=45&h=31&mode=stretch&up.colorspace=linear&format=png",
        ),
        (
            "upscale_srgb",
            FixtureId::AlphaOverlayPerpPng,
            "w=45&h=31&mode=stretch&up.colorspace=srgb&format=png",
        ),
        // License red dot watermark
        ("watermark_red_dot", FixtureId::QuadRgbOpaquePng, "w=30&h=20&mode=stretch&watermark_red_dot=true&format=png"),
        // Output format interactions: JPEG (implicit white matte!), WebP lossless, PNG from JPEG
        (
            "format_jpg_alpha_white_matte",
            FixtureId::AlphaStressDirtyRgbPng,
            "w=25&h=17&mode=stretch&format=jpg&quality=95",
        ),
        (
            "format_jpg_explicit_bgcolor",
            FixtureId::AlphaStressDirtyRgbPng,
            "w=25&h=17&mode=stretch&bgcolor=2040E0&format=jpg&quality=95",
        ),
        (
            "format_webp_lossless_alpha",
            FixtureId::AlphaStressDirtyRgbPng,
            "w=25&h=17&mode=stretch&format=webp&webp.lossless=true",
        ),
        (
            "format_png_from_jpeg_pad",
            FixtureId::QuadRgbOpaqueJpg,
            "w=30&h=30&mode=pad&bgcolor=102030&format=png",
        ),
        // Kitchen-sink combined server query
        (
            "kitchen_sink_server_query",
            FixtureId::TrimWhitespaceAsymPng,
            "trim.threshold=20&srotate=90&w=32&h=32&mode=pad&bgcolor=203040&s.roundcorners=15&s.contrast=0.1&rotate=90&format=png",
        ),
    ];

    for (suffix, fix, query) in cmd_cases {
        out.push(GraphCase {
            name: format!("l2_cmd_{suffix}"),
            category: CaseCategory::ServerCommandString,
            inputs: vec![(0, fix)],
            output_ids: vec![1],
            framewise: Framewise::Steps(vec![Node::CommandString {
                kind: CommandStringKind::ImageResizer4,
                value: query.to_owned(),
                decode: Some(0),
                encode: Some(1),
                watermarks: None,
            }]),
            supports_raw_capture: false,
        });
    }

    // 2B. Watermark server CommandString cases (ImageMargins, ImagePercentage, CanvasMargins, CanvasPercentage,
    //     stacked 2 watermarks, opacity < 1, fit modes, min_canvas skip)
    let wm_image_pct = Watermark {
        io_id: 2,
        gravity: Some(ConstraintGravity::Percentage { x: 80.0, y: 80.0 }),
        fit_box: Some(WatermarkConstraintBox::ImagePercentage {
            x1: 10.0,
            y1: 10.0,
            x2: 90.0,
            y2: 90.0,
        }),
        fit_mode: Some(WatermarkConstraintMode::Within),
        min_canvas_width: None,
        min_canvas_height: None,
        opacity: Some(0.6),
        hints: None,
    };
    let wm_canvas_margins = Watermark {
        io_id: 3,
        gravity: Some(ConstraintGravity::Percentage { x: 10.0, y: 10.0 }),
        fit_box: Some(WatermarkConstraintBox::CanvasMargins {
            left: 2,
            top: 2,
            right: 2,
            bottom: 2,
        }),
        fit_mode: Some(WatermarkConstraintMode::Fit),
        min_canvas_width: None,
        min_canvas_height: None,
        opacity: Some(0.75),
        hints: None,
    };

    out.push(GraphCase {
        name: "l2_cmd_watermark_stacked_image_and_canvas_on_pad".to_owned(),
        category: CaseCategory::ServerCommandString,
        inputs: vec![
            (0, FixtureId::AlphaStressDirtyRgbPng),
            (2, FixtureId::AlphaOverlayPerpPng),
            (3, FixtureId::TinyWatermarkBadgePng),
        ],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![Node::CommandString {
            kind: CommandStringKind::ImageResizer4,
            value: "w=40&h=40&mode=pad&bgcolor=203050&format=png".to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: Some(vec![wm_image_pct.clone(), wm_canvas_margins.clone()]),
        }]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l2_cmd_watermark_image_margins_fitcrop".to_owned(),
        category: CaseCategory::ServerCommandString,
        inputs: vec![(0, FixtureId::QuadRgbOpaqueJpg), (2, FixtureId::AlphaOverlayPerpPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![Node::CommandString {
            kind: CommandStringKind::ImageResizer4,
            value: "w=36&h=24&mode=stretch&format=png".to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: Some(vec![Watermark {
                io_id: 2,
                gravity: Some(ConstraintGravity::Center),
                fit_box: Some(WatermarkConstraintBox::ImageMargins {
                    left: 3,
                    top: 2,
                    right: 3,
                    bottom: 2,
                }),
                fit_mode: Some(WatermarkConstraintMode::FitCrop),
                min_canvas_width: Some(10),
                min_canvas_height: Some(10),
                opacity: Some(0.5),
                hints: None,
            }]),
        }]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l2_cmd_watermark_canvas_pct_distort_and_min_skip".to_owned(),
        category: CaseCategory::ServerCommandString,
        inputs: vec![
            (0, FixtureId::QuadRgbOpaquePng),
            (2, FixtureId::TinyWatermarkBadgePng),
            (3, FixtureId::AlphaOverlayPerpPng),
        ],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![Node::CommandString {
            kind: CommandStringKind::ImageResizer4,
            value: "w=32&h=32&mode=pad&bgcolor=112233&format=png".to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: Some(vec![
                Watermark {
                    io_id: 2,
                    gravity: Some(ConstraintGravity::Percentage { x: 100.0, y: 0.0 }),
                    fit_box: Some(WatermarkConstraintBox::CanvasPercentage {
                        x1: 50.0,
                        y1: 0.0,
                        x2: 100.0,
                        y2: 50.0,
                    }),
                    fit_mode: Some(WatermarkConstraintMode::Distort),
                    min_canvas_width: None,
                    min_canvas_height: None,
                    opacity: Some(0.8),
                    hints: None,
                },
                // Skipped because min_canvas_width=200 > 32
                Watermark {
                    io_id: 3,
                    gravity: Some(ConstraintGravity::Center),
                    fit_box: None,
                    fit_mode: Some(WatermarkConstraintMode::Within),
                    min_canvas_width: Some(200),
                    min_canvas_height: Some(200),
                    opacity: Some(1.0),
                    hints: None,
                },
            ]),
        }]),
        supports_raw_capture: false,
    });

    // 2C. Animated 2-frame GIF through CommandString (multi-frame execute_many!)
    out.push(GraphCase {
        name: "l2_cmd_animated_gif_resize_rotate_pad".to_owned(),
        category: CaseCategory::ServerCommandString,
        inputs: vec![(0, FixtureId::Animated2FrameGif)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![Node::CommandString {
            kind: CommandStringKind::ImageResizer4,
            value: "w=20&h=20&mode=pad&rotate=90&format=gif".to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: None,
        }]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l2_cmd_animated_gif_with_watermark".to_owned(),
        category: CaseCategory::ServerCommandString,
        inputs: vec![(0, FixtureId::Animated2FrameGif), (2, FixtureId::TinyWatermarkBadgePng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![Node::CommandString {
            kind: CommandStringKind::ImageResizer4,
            value: "w=24&h=18&format=gif".to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: Some(vec![Watermark {
                io_id: 2,
                gravity: Some(ConstraintGravity::Percentage { x: 100.0, y: 100.0 }),
                fit_box: Some(WatermarkConstraintBox::ImagePercentage {
                    x1: 40.0,
                    y1: 40.0,
                    x2: 100.0,
                    y2: 100.0,
                }),
                fit_mode: Some(WatermarkConstraintMode::Within),
                min_canvas_width: None,
                min_canvas_height: None,
                opacity: Some(0.8),
                hints: None,
            }]),
        }]),
        supports_raw_capture: false,
    });
}

// ============================================================================
// Layer 3: DAG topology, fan-out ownership, diamonds, pyramids, & negative errors
// ============================================================================

fn build_layer3_dag_topology_and_errors(out: &mut Vec<GraphCase>) {
    // 3A. Fan-out from single Decode into 3 branches:
    //     Branch A: Crop (MutProtect!) -> Encode(1)
    //     Branch B: Resample2D -> Encode(2)
    //     Branch C: untouched read-only -> Encode(3)
    out.push(GraphCase {
        name: "l3_dag_fanout_decode_crop_resample_raw".to_owned(),
        category: CaseCategory::DagOwnership,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1, 2, 3],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::Crop { x1: 3, y1: 2, x2: 29, y2: 19 }),
                (2, Node::Resample2D { w: 19, h: 13, hints: None }),
                (3, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                (4, Node::Encode { io_id: 2, preset: lodepng_fast() }),
                (5, Node::Encode { io_id: 3, preset: lodepng_fast() }),
            ],
            vec![
                (0, 1, EdgeKind::Input),
                (0, 2, EdgeKind::Input),
                (0, 5, EdgeKind::Input),
                (1, 3, EdgeKind::Input),
                (2, 4, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: false,
    });

    // 3B. Fan-out from single Decode into 2 mutating Crop + Flip + ExpandCanvas branches
    out.push(GraphCase {
        name: "l3_dag_fanout_decode_two_crops_and_flips".to_owned(),
        category: CaseCategory::DagOwnership,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1, 2],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::Crop { x1: 0, y1: 0, x2: 20, y2: 15 }),
                (2, Node::Crop { x1: 10, y1: 5, x2: 35, y2: 21 }),
                (3, Node::FlipH),
                (4, Node::Rotate90),
                (5, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                (6, Node::Encode { io_id: 2, preset: lodepng_fast() }),
            ],
            vec![
                (0, 1, EdgeKind::Input),
                (0, 2, EdgeKind::Input),
                (1, 3, EdgeKind::Input),
                (2, 4, EdgeKind::Input),
                (3, 5, EdgeKind::Input),
                (4, 6, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: false,
    });

    // 3C. Diamond DAG: Decode -> Branch A (Resample) + Branch B (ExpandCanvas) -> DrawImageExact(A onto B)
    out.push(GraphCase {
        name: "l3_dag_diamond_draw_image_exact".to_owned(),
        category: CaseCategory::DagOwnership,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::Resample2D { w: 21, h: 13, hints: None }),
                (
                    2,
                    Node::ExpandCanvas {
                        left: 4,
                        top: 3,
                        right: 4,
                        bottom: 3,
                        color: hex_color("301060FF"),
                    },
                ),
                (
                    3,
                    Node::DrawImageExact {
                        x: 6,
                        y: 4,
                        w: 21,
                        h: 13,
                        blend: Some(CompositingMode::Compose),
                        hints: None,
                    },
                ),
                (4, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![
                (0, 1, EdgeKind::Input),
                (0, 2, EdgeKind::Input),
                (1, 3, EdgeKind::Input),
                (2, 3, EdgeKind::Canvas),
                (3, 4, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: true,
    });

    // 3D. Diamond DAG with CopyRectToCanvas: Decode -> Branch A (Rotate180) + Branch B (CreateCanvas) -> CopyRect
    out.push(GraphCase {
        name: "l3_dag_diamond_copy_rect_from_self_branches".to_owned(),
        category: CaseCategory::DagOwnership,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::Rotate180),
                (2, Node::FlipV),
                (3, Node::CopyRectToCanvas { from_x: 3, from_y: 2, w: 17, h: 11, x: 5, y: 4 }),
                (4, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![
                (0, 1, EdgeKind::Input),
                (0, 2, EdgeKind::Input),
                (1, 3, EdgeKind::Input),
                (2, 3, EdgeKind::Canvas),
                (3, 4, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: true,
    });

    // 3E. 4-output pyramid (1 Decode -> 4 Constrain/Resample -> 4 lossless PNGs)
    out.push(GraphCase {
        name: "l3_dag_4output_pyramid_constrain".to_owned(),
        category: CaseCategory::DagOwnership,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1, 2, 3, 4],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (
                    1,
                    Node::Constrain(Constraint {
                        mode: ConstraintMode::Within,
                        w: Some(25),
                        h: Some(25),
                        hints: None,
                        gravity: None,
                        canvas_color: None,
                    }),
                ),
                (
                    2,
                    Node::Constrain(Constraint {
                        mode: ConstraintMode::FitCrop,
                        w: Some(18),
                        h: Some(18),
                        hints: None,
                        gravity: Some(ConstraintGravity::Center),
                        canvas_color: None,
                    }),
                ),
                (
                    3,
                    Node::Constrain(Constraint {
                        mode: ConstraintMode::Distort,
                        w: Some(15),
                        h: Some(21),
                        hints: None,
                        gravity: None,
                        canvas_color: Some(hex_color("FF0080FF")),
                    }),
                ),
                (
                    4,
                    Node::Resample2D {
                        w: 11,
                        h: 9,
                        hints: hints_basic(
                            Some(ScalingFloatspace::Srgb),
                            Some(hex_color("104080FF")),
                            Some(ResampleWhen::Always),
                            None,
                            None,
                        ),
                    },
                ),
                (5, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                (6, Node::Encode { io_id: 2, preset: lodepng_fast() }),
                (7, Node::Encode { io_id: 3, preset: lodepng_fast() }),
                (8, Node::Encode { io_id: 4, preset: lodepng_fast() }),
            ],
            vec![
                (0, 1, EdgeKind::Input),
                (0, 2, EdgeKind::Input),
                (0, 3, EdgeKind::Input),
                (0, 4, EdgeKind::Input),
                (1, 5, EdgeKind::Input),
                (2, 6, EdgeKind::Input),
                (3, 7, EdgeKind::Input),
                (4, 8, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: false,
    });

    // 3F. Region (negative/out-of-bounds expansion) & RegionPercent
    out.push(GraphCase {
        name: "l3_region_out_of_bounds_bg_fill".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Region {
                x1: -4,
                y1: -3,
                x2: 41,
                y2: 26,
                background_color: hex_color("8040C0CC"),
            },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l3_region_percent_partial_oob".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::RegionPercent {
                x1: -10.0,
                y1: 10.0,
                x2: 90.0,
                y2: 115.0,
                background_color: hex_color("20E040FF"),
            },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });

    // 3G. Deep multi-op canvas chain (exercises every compositing transition sequentially)
    out.push(GraphCase {
        name: "l3_deep_canvas_chain_all_compositors".to_owned(),
        category: CaseCategory::ResampleComposite,
        inputs: vec![
            (0, FixtureId::AlphaStressDirtyRgbPng),
            (1, FixtureId::AlphaOverlayPerpPng),
            (2, FixtureId::QuadRgbOpaqueJpg),
        ],
        output_ids: vec![3],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::Decode { io_id: 1, commands: None }),
                (2, Node::Decode { io_id: 2, commands: None }),
                (
                    3,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 41,
                        h: 29,
                        color: hex_color("302050FF"),
                    },
                ),
                (
                    4,
                    Node::DrawImageExact {
                        x: 2,
                        y: 2,
                        w: 31,
                        h: 21,
                        blend: Some(CompositingMode::Compose),
                        hints: None,
                    },
                ),
                (5, Node::FillRect { x1: 0, y1: 0, x2: 10, y2: 7, color: hex_color("FF2020AA") }),
                (6, Node::CopyRectToCanvas { from_x: 4, from_y: 3, w: 15, h: 11, x: 22, y: 14 }),
                (
                    7,
                    Node::DrawImageExact {
                        x: 8,
                        y: 6,
                        w: 23,
                        h: 15,
                        blend: Some(CompositingMode::Compose),
                        hints: None,
                    },
                ),
                (
                    8,
                    Node::RoundImageCorners {
                        radius: RoundCornersMode::Pixels(5.0),
                        background_color: Color::Transparent,
                    },
                ),
                (9, Node::Encode { io_id: 3, preset: lodepng_fast() }),
            ],
            vec![
                (0, 4, EdgeKind::Input),
                (3, 4, EdgeKind::Canvas),
                (4, 5, EdgeKind::Input),
                (2, 6, EdgeKind::Input),
                (5, 6, EdgeKind::Canvas),
                (1, 7, EdgeKind::Input),
                (6, 7, EdgeKind::Canvas),
                (7, 8, EdgeKind::Input),
                (8, 9, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: true,
    });

    // 3H. Multi-frame animated GIF in explicit Graph mode (Decode -> Resample -> Encode GIF)
    out.push(GraphCase {
        name: "l3_dag_animated_gif_graph_resample".to_owned(),
        category: CaseCategory::DagOwnership,
        inputs: vec![(0, FixtureId::Animated2FrameGif)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::Resample2D { w: 18, h: 14, hints: None }),
                (2, Node::Encode { io_id: 1, preset: EncoderPreset::Gif }),
            ],
            vec![(0, 1, EdgeKind::Input), (1, 2, EdgeKind::Input)],
        ),
        supports_raw_capture: false,
    });

    // 3I. CreateCanvas -> 2 read-only Encodes (tests CreateCanvas fan-out without mutation!)
    out.push(GraphCase {
        name: "l3_dag_fanout_create_canvas_dual_encode".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![],
        output_ids: vec![1, 2],
        framewise: graph_from(
            vec![
                (
                    0,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 17,
                        h: 13,
                        color: hex_color("AA33CC99"),
                    },
                ),
                (1, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                (2, Node::Encode { io_id: 2, preset: png32_preset() }),
            ],
            vec![(0, 1, EdgeKind::Input), (0, 2, EdgeKind::Input)],
        ),
        supports_raw_capture: false,
    });

    // 3J. Expected-error negative graphs (must fail cleanly on both HEAD and pinned releases!)
    out.push(GraphCase {
        name: "l3_err_draw_image_oob".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (
                    1,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 20,
                        h: 20,
                        color: Color::Transparent,
                    },
                ),
                (2, Node::DrawImageExact { x: 15, y: 15, w: 10, h: 10, blend: None, hints: None }),
                (3, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![(0, 2, EdgeKind::Input), (1, 2, EdgeKind::Canvas), (2, 3, EdgeKind::Input)],
        ),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l3_err_fill_rect_oob".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::CreateCanvas { format: PixelFormat::Bgra32, w: 10, h: 10, color: Color::Black },
            Node::FillRect { x1: 5, y1: 5, x2: 15, y2: 10, color: hex_color("FF0000FF") },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l3_err_create_canvas_zero_dim".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::CreateCanvas { format: PixelFormat::Bgra32, w: 0, h: 10, color: Color::Black },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l3_err_draw_image_missing_canvas".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::DrawImageExact { x: 0, y: 0, w: 10, h: 10, blend: None, hints: None }),
                (2, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![(0, 1, EdgeKind::Input), (1, 2, EdgeKind::Input)],
        ),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l3_err_draw_image_bad_resample_when".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (
                    1,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 20,
                        h: 20,
                        color: Color::Transparent,
                    },
                ),
                (
                    2,
                    Node::DrawImageExact {
                        x: 0,
                        y: 0,
                        w: 10,
                        h: 10,
                        blend: None,
                        hints: hints_basic(None, None, Some(ResampleWhen::SizeDiffers), None, None),
                    },
                ),
                (3, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![(0, 2, EdgeKind::Input), (1, 2, EdgeKind::Canvas), (2, 3, EdgeKind::Input)],
        ),
        supports_raw_capture: false,
    });
}

// ============================================================================
// Layer 4: Deterministic seeded random DAG & CommandString generator (200 cases)
// ============================================================================

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, lo: u32, hi_excl: u32) -> u32 {
        lo + (self.next_u64() % u64::from(hi_excl - lo)) as u32
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.next_u64() % (items.len() as u64)) as usize]
    }

    fn coin(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }
}

fn rand_color(rng: &mut SplitMix64) -> Color {
    match rng.range(0, 6) {
        0 => Color::Transparent,
        1 => Color::Black,
        2 => hex_color("FFFFFFFF"),
        3 => hex_color("FF20A0FF"),
        4 => hex_color("10D09080"),
        _ => hex_color("F0C01055"),
    }
}

fn build_layer4_random_dags(out: &mut Vec<GraphCase>) {
    let mut rng = SplitMix64(0x5EED_C0DE_4F10_A785);
    let source_fixtures = [
        FixtureId::QuadRgbOpaquePng,
        FixtureId::QuadRgbOpaqueJpg,
        FixtureId::AlphaStressDirtyRgbPng,
        FixtureId::AlphaOverlayPerpPng,
        FixtureId::CheckerLinearSrgbPng,
    ];

    for idx in 0..200u32 {
        if idx % 4 == 0 {
            // 50 random CommandString server queries
            out.push(gen_random_command_string_case(idx, &mut rng, &source_fixtures));
        } else {
            // 150 random multi-node valid DAGs (with compositing, mutations, fan-outs, dual encodes)
            out.push(gen_random_dag_case(idx, &mut rng, &source_fixtures));
        }
    }
}

fn gen_random_command_string_case(
    idx: u32,
    rng: &mut SplitMix64,
    source_fixtures: &[FixtureId],
) -> GraphCase {
    let fix = *rng.pick(source_fixtures);
    let mut parts: Vec<String> = Vec::new();
    let w = rng.range(10, 38);
    let h = rng.range(10, 30);
    let mode = *rng.pick(&["max", "pad", "crop", "stretch"]);
    parts.push(format!("w={w}&h={h}&mode={mode}"));

    if rng.coin(1, 2) {
        let bg = *rng.pick(&["FF00FF", "10C0A080", "FFFFFF", "203040"]);
        parts.push(format!("bgcolor={bg}"));
    }
    if rng.coin(1, 3) {
        let rot = *rng.pick(&[90, 180, 270]);
        parts.push(format!("srotate={rot}"));
    }
    if rng.coin(1, 3) {
        let fl = *rng.pick(&["h", "v", "xy"]);
        parts.push(format!("sflip={fl}"));
    }
    if rng.coin(1, 3) {
        let rc = *rng.pick(&["15", "30", "10,20,30,5"]);
        parts.push(format!("s.roundcorners={rc}"));
    }
    if rng.coin(1, 3) {
        let filt = *rng.pick(&[
            "s.alpha=0.6",
            "s.sepia=true",
            "s.grayscale=bt709",
            "s.contrast=0.2",
            "s.brightness=-0.1",
            "s.saturation=0.3",
        ]);
        parts.push(filt.to_owned());
    }
    if rng.coin(1, 3) {
        let cs = *rng.pick(&["linear", "srgb"]);
        parts.push(format!("down.colorspace={cs}&up.colorspace={cs}"));
    }
    if rng.coin(1, 4) {
        let rot = *rng.pick(&[90, 180, 270]);
        parts.push(format!("rotate={rot}"));
    }
    if rng.coin(1, 5) {
        parts.push("watermark_red_dot=true".to_owned());
    }
    parts.push("format=png".to_owned());

    let mut inputs = vec![(0, fix)];
    let watermarks = if rng.coin(1, 3) {
        let wm_fix = *rng.pick(&[FixtureId::AlphaOverlayPerpPng, FixtureId::TinyWatermarkBadgePng]);
        inputs.push((2, wm_fix));
        let fit_box = match rng.range(0, 3) {
            0 => Some(WatermarkConstraintBox::ImagePercentage {
                x1: 10.0,
                y1: 10.0,
                x2: 90.0,
                y2: 90.0,
            }),
            1 => Some(WatermarkConstraintBox::CanvasPercentage {
                x1: 5.0,
                y1: 5.0,
                x2: 95.0,
                y2: 95.0,
            }),
            _ => None,
        };
        Some(vec![Watermark {
            io_id: 2,
            gravity: Some(ConstraintGravity::Center),
            fit_box,
            fit_mode: Some(*rng.pick(&[
                WatermarkConstraintMode::Within,
                WatermarkConstraintMode::Fit,
                WatermarkConstraintMode::FitCrop,
            ])),
            min_canvas_width: None,
            min_canvas_height: None,
            opacity: Some(*rng.pick(&[0.5, 0.75, 1.0])),
            hints: None,
        }])
    } else {
        None
    };

    GraphCase {
        name: format!("l4_rand_cmd_{idx:03}"),
        category: CaseCategory::RandomDag,
        inputs,
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![Node::CommandString {
            kind: CommandStringKind::ImageResizer4,
            value: parts.join("&"),
            decode: Some(0),
            encode: Some(1),
            watermarks,
        }]),
        supports_raw_capture: false,
    }
}

fn gen_random_dag_case(idx: u32, rng: &mut SplitMix64, source_fixtures: &[FixtureId]) -> GraphCase {
    let mut nodes: Vec<(i32, Node)> = Vec::new();
    let mut edges: Vec<(i32, i32, EdgeKind)> = Vec::new();
    let mut inputs: Vec<(i32, FixtureId)> = Vec::new();
    let mut next_node_id: i32 = 0;
    let mut next_io_id: i32 = 0;

    // Track (node_id, w, h) for the active main canvas/frame
    let (mut cur_id, mut cur_w, mut cur_h) = if rng.coin(1, 3) {
        // Start from CreateCanvas
        let cw = rng.range(16, 36);
        let ch = rng.range(14, 28);
        let fmt = *rng.pick(&[PixelFormat::Bgr32, PixelFormat::Bgra32]);
        let color = rand_color(rng);
        let id = next_node_id;
        next_node_id += 1;
        nodes.push((id, Node::CreateCanvas { format: fmt, w: cw as usize, h: ch as usize, color }));
        (id, cw, ch)
    } else {
        // Start from Decode
        let fix = *rng.pick(source_fixtures);
        let (w, h) = fix.dims();
        let io_id = next_io_id;
        next_io_id += 1;
        inputs.push((io_id, fix));
        let id = next_node_id;
        next_node_id += 1;
        nodes.push((id, Node::Decode { io_id, commands: None }));
        (id, w, h)
    };

    // Optional early fan-out anchor to attach a second encode branch later
    let mut side_branch_source: Option<(i32, u32, u32)> = None;
    let steps = rng.range(2, 6);

    for step in 0..steps {
        if step == 1 && rng.coin(1, 3) {
            side_branch_source = Some((cur_id, cur_w, cur_h));
        }

        let op_choice = rng.range(0, 12);
        match op_choice {
            0 | 1 => {
                // DrawImageExact onto current frame as canvas
                let ov_fix = *rng.pick(source_fixtures);
                let io_id = next_io_id;
                next_io_id += 1;
                inputs.push((io_id, ov_fix));
                let dec_id = next_node_id;
                next_node_id += 1;
                nodes.push((dec_id, Node::Decode { io_id, commands: None }));

                let full = rng.coin(1, 3);
                let (x, y, dw, dh) = if full {
                    (0, 0, cur_w, cur_h)
                } else {
                    let x = rng.range(0, (cur_w / 3).max(1));
                    let y = rng.range(0, (cur_h / 3).max(1));
                    let dw = rng.range(4, (cur_w - x).max(5));
                    let dh = rng.range(4, (cur_h - y).max(5));
                    (x, y, dw, dh)
                };
                let blend = *rng.pick(&[
                    None,
                    Some(CompositingMode::Compose),
                    Some(CompositingMode::Overwrite),
                ]);
                let cs = *rng.pick(&[ScalingFloatspace::Linear, ScalingFloatspace::Srgb]);
                let draw_id = next_node_id;
                next_node_id += 1;
                nodes.push((
                    draw_id,
                    Node::DrawImageExact {
                        x,
                        y,
                        w: dw,
                        h: dh,
                        blend,
                        hints: hints_basic(Some(cs), None, None, None, None),
                    },
                ));
                edges.push((dec_id, draw_id, EdgeKind::Input));
                edges.push((cur_id, draw_id, EdgeKind::Canvas));
                cur_id = draw_id;
            }
            2 => {
                // Resample2D
                let nw = rng.range(12, 36);
                let nh = rng.range(10, 28);
                let bg = if rng.coin(1, 2) { Some(rand_color(rng)) } else { None };
                let cs = *rng.pick(&[ScalingFloatspace::Linear, ScalingFloatspace::Srgb]);
                let id = next_node_id;
                next_node_id += 1;
                nodes.push((
                    id,
                    Node::Resample2D {
                        w: nw,
                        h: nh,
                        hints: hints_basic(Some(cs), bg, Some(ResampleWhen::Always), None, None),
                    },
                ));
                edges.push((cur_id, id, EdgeKind::Input));
                cur_id = id;
                cur_w = nw;
                cur_h = nh;
            }
            3 => {
                // FillRect (guaranteed in-bounds)
                let x1 = rng.range(0, (cur_w - 2).max(1));
                let y1 = rng.range(0, (cur_h - 2).max(1));
                let x2 = rng.range(x1 + 1, cur_w + 1);
                let y2 = rng.range(y1 + 1, cur_h + 1);
                let id = next_node_id;
                next_node_id += 1;
                nodes.push((id, Node::FillRect { x1, y1, x2, y2, color: rand_color(rng) }));
                edges.push((cur_id, id, EdgeKind::Input));
                cur_id = id;
            }
            4 => {
                // ExpandCanvas
                let l = rng.range(0, 4);
                let t = rng.range(0, 4);
                let r = rng.range(1, 5);
                let b = rng.range(1, 5);
                let id = next_node_id;
                next_node_id += 1;
                nodes.push((
                    id,
                    Node::ExpandCanvas {
                        left: l,
                        top: t,
                        right: r,
                        bottom: b,
                        color: rand_color(rng),
                    },
                ));
                edges.push((cur_id, id, EdgeKind::Input));
                cur_id = id;
                cur_w += l + r;
                cur_h += t + b;
            }
            5 => {
                // CopyRectToCanvas from another decoded fixture
                let src_fix = *rng.pick(source_fixtures);
                let (sw, sh) = src_fix.dims();
                let io_id = next_io_id;
                next_io_id += 1;
                inputs.push((io_id, src_fix));
                let dec_id = next_node_id;
                next_node_id += 1;
                nodes.push((dec_id, Node::Decode { io_id, commands: None }));

                let max_cw = cur_w.min(sw);
                let max_ch = cur_h.min(sh);
                let cw = rng.range(2, max_cw.max(3));
                let ch = rng.range(2, max_ch.max(3));
                let from_x = rng.range(0, (sw - cw).max(1));
                let from_y = rng.range(0, (sh - ch).max(1));
                let x = rng.range(0, (cur_w - cw).max(1));
                let y = rng.range(0, (cur_h - ch).max(1));
                let copy_id = next_node_id;
                next_node_id += 1;
                nodes
                    .push((copy_id, Node::CopyRectToCanvas { from_x, from_y, w: cw, h: ch, x, y }));
                edges.push((dec_id, copy_id, EdgeKind::Input));
                edges.push((cur_id, copy_id, EdgeKind::Canvas));
                cur_id = copy_id;
            }
            6 => {
                // Crop (keep >= 8x8)
                if cur_w >= 12 && cur_h >= 12 {
                    let x1 = rng.range(0, 3);
                    let y1 = rng.range(0, 3);
                    let x2 = rng.range(x1 + 8, cur_w + 1);
                    let y2 = rng.range(y1 + 8, cur_h + 1);
                    let id = next_node_id;
                    next_node_id += 1;
                    nodes.push((id, Node::Crop { x1, y1, x2, y2 }));
                    edges.push((cur_id, id, EdgeKind::Input));
                    cur_id = id;
                    cur_w = x2 - x1;
                    cur_h = y2 - y1;
                }
            }
            7 => {
                // Flip / Rotate / Transpose
                let (node, swap) = match rng.range(0, 6) {
                    0 => (Node::FlipH, false),
                    1 => (Node::FlipV, false),
                    2 => (Node::Rotate90, true),
                    3 => (Node::Rotate180, false),
                    4 => (Node::Rotate270, true),
                    _ => (Node::Transpose, true),
                };
                let id = next_node_id;
                next_node_id += 1;
                nodes.push((id, node));
                edges.push((cur_id, id, EdgeKind::Input));
                cur_id = id;
                if swap {
                    std::mem::swap(&mut cur_w, &mut cur_h);
                }
            }
            8 => {
                // RoundImageCorners
                let id = next_node_id;
                next_node_id += 1;
                nodes.push((
                    id,
                    Node::RoundImageCorners {
                        radius: RoundCornersMode::Percentage(*rng.pick(&[15.0, 30.0, 50.0])),
                        background_color: rand_color(rng),
                    },
                ));
                edges.push((cur_id, id, EdgeKind::Input));
                cur_id = id;
            }
            9 => {
                // ColorFilterSrgb
                let filt = *rng.pick(&[
                    ColorFilterSrgb::Alpha(0.6),
                    ColorFilterSrgb::Invert,
                    ColorFilterSrgb::Sepia,
                    ColorFilterSrgb::GrayscaleNtsc,
                    ColorFilterSrgb::GrayscaleBt709,
                    ColorFilterSrgb::Contrast(0.2),
                    ColorFilterSrgb::Brightness(0.1),
                    ColorFilterSrgb::Saturation(-0.3),
                ]);
                let id = next_node_id;
                next_node_id += 1;
                nodes.push((id, Node::ColorFilterSrgb(filt)));
                edges.push((cur_id, id, EdgeKind::Input));
                cur_id = id;
            }
            10 => {
                // Region (with slight expansion)
                let id = next_node_id;
                next_node_id += 1;
                let x1 = -2i32;
                let y1 = -1i32;
                let x2 = (cur_w as i32) + 2;
                let y2 = (cur_h as i32) + 1;
                nodes
                    .push((id, Node::Region { x1, y1, x2, y2, background_color: rand_color(rng) }));
                edges.push((cur_id, id, EdgeKind::Input));
                cur_id = id;
                cur_w = (x2 - x1) as u32;
                cur_h = (y2 - y1) as u32;
            }
            _ => {
                // Watermark
                let wm_fix =
                    *rng.pick(&[FixtureId::AlphaOverlayPerpPng, FixtureId::TinyWatermarkBadgePng]);
                let io_id = next_io_id;
                next_io_id += 1;
                inputs.push((io_id, wm_fix));
                let id = next_node_id;
                next_node_id += 1;
                nodes.push((
                    id,
                    Node::Watermark(Watermark {
                        io_id,
                        gravity: Some(ConstraintGravity::Center),
                        fit_box: Some(WatermarkConstraintBox::ImagePercentage {
                            x1: 10.0,
                            y1: 10.0,
                            x2: 90.0,
                            y2: 90.0,
                        }),
                        fit_mode: Some(WatermarkConstraintMode::Within),
                        min_canvas_width: None,
                        min_canvas_height: None,
                        opacity: Some(*rng.pick(&[0.5, 0.8, 1.0])),
                        hints: None,
                    }),
                ));
                edges.push((cur_id, id, EdgeKind::Input));
                cur_id = id;
            }
        }
    }

    // Encode main output
    let main_out_io = 100;
    let enc_main = next_node_id;
    next_node_id += 1;
    nodes.push((enc_main, Node::Encode { io_id: main_out_io, preset: lodepng_fast() }));
    edges.push((cur_id, enc_main, EdgeKind::Input));
    let mut output_ids = vec![main_out_io];

    // If we captured a fan-out point AND it wasn't consumed in-place without MutProtect,
    // wait: only attach a read-only Resample/Encode side branch when the anchor wasn't consumed
    // directly by an unprotected mutator! In Imageflow, `Resample2D` and `Encode` are non-mutating
    // readers, while `FillRect`/`DrawImageExact`/`RoundImageCorners`/`ColorFilterSrgb` consume their parent!
    // So attach a second `Encode` ONLY when `cur_id` itself can fan out cleanly to a second branch
    // (or when `side_branch_source` has only non-consuming children — check `edges`!).
    if let Some((src_id, _sw, _sh)) = side_branch_source {
        let already_consumed = edges.iter().any(|&(from, to, kind)| {
            from == src_id
                && (kind == EdgeKind::Canvas
                    || nodes.iter().any(|(nid, n)| {
                        *nid == to
                            && matches!(
                                n,
                                Node::FillRect { .. }
                                    | Node::RoundImageCorners { .. }
                                    | Node::ColorFilterSrgb(_)
                                    | Node::ColorMatrixSrgb { .. }
                                    | Node::Watermark(_)
                                    | Node::WatermarkRedDot
                                    | Node::WhiteBalanceHistogramAreaThresholdSrgb { .. }
                            )
                    }))
        });
        if !already_consumed {
            let side_out_io = 101;
            let side_res = next_node_id;
            next_node_id += 1;
            nodes.push((side_res, Node::Resample2D { w: 12, h: 10, hints: None }));
            let enc_side = next_node_id;
            nodes.push((enc_side, Node::Encode { io_id: side_out_io, preset: lodepng_fast() }));
            edges.push((src_id, side_res, EdgeKind::Input));
            edges.push((side_res, enc_side, EdgeKind::Input));
            output_ids.push(side_out_io);
        }
    }

    let supports_raw_capture = output_ids.len() == 1;
    GraphCase {
        name: format!("l4_rand_dag_{idx:03}"),
        category: CaseCategory::RandomDag,
        inputs,
        output_ids,
        framewise: graph_from(nodes, edges),
        supports_raw_capture,
    }
}

// ============================================================================
// Layer 5: Nonsensical, self-cancelling, no-op-collapsing, dead-branch,
//          multi-pass InvalidateGraph, 6-way MutProtect, & cycle/topology stress
// ============================================================================

fn build_layer5_nonsensical_and_graph_stress(out: &mut Vec<GraphCase>) {
    // 5A. Reference canonical cases used as 0-LSB algebraic equivalence targets
    out.push(GraphCase {
        name: "l5_ref_alpha_identity".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });
    out.push(GraphCase {
        name: "l5_ref_jpeg_identity".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::QuadRgbOpaqueJpg)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });
    out.push(GraphCase {
        name: "l5_ref_trim_core".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::TrimWhitespaceAsymPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::CropWhitespace { threshold: 20, percent_padding: 0.0 },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });
    out.push(GraphCase {
        name: "l5_ref_canvas_magenta_21x15".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::CreateCanvas {
                format: PixelFormat::Bgra32,
                w: 21,
                h: 15,
                color: hex_color("FF2080FF"),
            },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });
    out.push(GraphCase {
        name: "l5_ref_canvas_teal_20x17".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::CreateCanvas {
                format: PixelFormat::Bgra32,
                w: 20,
                h: 17,
                color: hex_color("10C0A080"),
            },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });
    out.push(GraphCase {
        name: "l5_ref_canvas_slate_25x19".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::CreateCanvas {
                format: PixelFormat::Bgra32,
                w: 25,
                h: 19,
                color: hex_color("336699CC"),
            },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });
    out.push(GraphCase {
        name: "l5_ref_alpha_rot90".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Rotate90,
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });
    out.push(GraphCase {
        name: "l5_ref_alpha_fliph".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::FlipH,
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });
    out.push(GraphCase {
        name: "l5_ref_draw_exact_opaque_clean".to_owned(),
        category: CaseCategory::ResampleComposite,
        inputs: vec![(0, FixtureId::QuadRgbOpaqueJpg)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (
                    1,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 37,
                        h: 23,
                        color: Color::Black,
                    },
                ),
                // Put canvas in BlendWithSelf state with all-black pixels so this reference
                // takes the exact same DrawImageExact path as `l5_dead_overwritten_by_draw_image_exact_opaque`
                // (whose canvas is magenta + green rect), proving 0-LSB complete overwrite.
                (2, Node::FillRect { x1: 0, y1: 0, x2: 1, y2: 1, color: Color::Black }),
                (
                    3,
                    Node::DrawImageExact {
                        x: 0,
                        y: 0,
                        w: 37,
                        h: 23,
                        blend: Some(CompositingMode::Overwrite),
                        hints: hints_basic(Some(ScalingFloatspace::Linear), None, None, None, None),
                    },
                ),
                (4, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![
                (1, 2, EdgeKind::Input),
                (0, 3, EdgeKind::Input),
                (2, 3, EdgeKind::Canvas),
                (3, 4, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: true,
    });

    // 5B. Self-cancelling geometric & EXIF orientation identities
    let cancel_chains: Vec<(&str, Vec<Node>)> = vec![
        ("l5_cancel_flip_h_twice", vec![Node::FlipH, Node::FlipH]),
        ("l5_cancel_flip_v_twice", vec![Node::FlipV, Node::FlipV]),
        ("l5_cancel_flip_hv_rot180", vec![Node::FlipH, Node::FlipV, Node::Rotate180]),
        ("l5_cancel_rot90_rot270", vec![Node::Rotate90, Node::Rotate270]),
        (
            "l5_cancel_rot90_x4",
            vec![Node::Rotate90, Node::Rotate90, Node::Rotate90, Node::Rotate90],
        ),
        ("l5_cancel_rot180_twice", vec![Node::Rotate180, Node::Rotate180]),
        ("l5_cancel_transpose_twice", vec![Node::Transpose, Node::Transpose]),
        (
            "l5_cancel_apply_orient_involution_7",
            vec![Node::ApplyOrientation { flag: 7 }, Node::ApplyOrientation { flag: 7 }],
        ),
        (
            "l5_cancel_apply_orient_6_then_8",
            vec![Node::ApplyOrientation { flag: 6 }, Node::ApplyOrientation { flag: 8 }],
        ),
        (
            "l5_cancel_apply_orient_5_then_5",
            vec![Node::ApplyOrientation { flag: 5 }, Node::ApplyOrientation { flag: 5 }],
        ),
        (
            "l5_cancel_apply_orient_all_noops",
            vec![
                Node::ApplyOrientation { flag: 0 },
                Node::ApplyOrientation { flag: 1 },
                Node::ApplyOrientation { flag: 9 },
                Node::ApplyOrientation { flag: -1 },
            ],
        ),
        (
            "l5_cancel_dihedral_soup",
            vec![
                Node::FlipH,
                Node::Rotate90,
                Node::Transpose,
                Node::FlipV,
                Node::FlipV,
                Node::Transpose,
                Node::Rotate270,
                Node::FlipH,
            ],
        ),
    ];

    for (name, ops) in cancel_chains {
        let mut steps = Vec::with_capacity(ops.len() + 2);
        steps.push(Node::Decode { io_id: 0, commands: None });
        steps.extend(ops);
        steps.push(Node::Encode { io_id: 1, preset: lodepng_fast() });
        out.push(GraphCase {
            name: name.to_owned(),
            category: CaseCategory::ExactPixels,
            inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
            output_ids: vec![1],
            framewise: Framewise::Steps(steps),
            supports_raw_capture: true,
        });
    }

    // Individual ApplyOrientation flags 2..=8
    for flag in 2..=8 {
        out.push(GraphCase {
            name: format!("l5_apply_orient_flag_{flag}"),
            category: CaseCategory::ExactPixels,
            inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
            output_ids: vec![1],
            framewise: Framewise::Steps(vec![
                Node::Decode { io_id: 0, commands: None },
                Node::ApplyOrientation { flag },
                Node::Encode { io_id: 1, preset: lodepng_fast() },
            ]),
            supports_raw_capture: true,
        });
    }

    // 5C. Redundant / no-op collapse cascades
    let identity_matrix = [
        [1.0, 0.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 0.0, 0.0],
        [0.0, 0.0, 1.0, 0.0, 0.0],
        [0.0, 0.0, 0.0, 1.0, 0.0],
        [0.0, 0.0, 0.0, 0.0, 1.0],
    ];

    let noop_chains: Vec<(&str, FixtureId, Vec<Node>)> = vec![
        (
            "l5_noop_invert_twice",
            FixtureId::AlphaStressDirtyRgbPng,
            vec![
                Node::ColorFilterSrgb(ColorFilterSrgb::Invert),
                Node::ColorFilterSrgb(ColorFilterSrgb::Invert),
            ],
        ),
        (
            "l5_noop_identity_color_matrix_x3",
            FixtureId::AlphaStressDirtyRgbPng,
            vec![
                Node::ColorMatrixSrgb { matrix: identity_matrix },
                Node::ColorMatrixSrgb { matrix: identity_matrix },
                Node::ColorMatrixSrgb { matrix: identity_matrix },
            ],
        ),
        (
            "l5_noop_zero_color_filters",
            FixtureId::AlphaStressDirtyRgbPng,
            vec![
                Node::ColorFilterSrgb(ColorFilterSrgb::Alpha(1.0)),
                Node::ColorFilterSrgb(ColorFilterSrgb::Brightness(0.0)),
                Node::ColorFilterSrgb(ColorFilterSrgb::Contrast(0.0)),
                Node::ColorFilterSrgb(ColorFilterSrgb::Saturation(0.0)),
            ],
        ),
        (
            "l5_noop_round_corners_zero_radius",
            FixtureId::AlphaStressDirtyRgbPng,
            vec![
                Node::RoundImageCorners {
                    radius: RoundCornersMode::Percentage(0.0),
                    background_color: Color::Transparent,
                },
                Node::RoundImageCorners {
                    radius: RoundCornersMode::Pixels(0.0),
                    background_color: Color::Transparent,
                },
            ],
        ),
        (
            "l5_noop_expand_zero_x3",
            FixtureId::AlphaStressDirtyRgbPng,
            vec![
                Node::ExpandCanvas {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                    color: Color::Transparent,
                },
                Node::ExpandCanvas {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                    color: Color::Transparent,
                },
                Node::ExpandCanvas {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                    color: Color::Transparent,
                },
            ],
        ),
        (
            "l5_noop_full_crop_and_region_chain",
            FixtureId::AlphaStressDirtyRgbPng,
            vec![
                Node::Crop { x1: 0, y1: 0, x2: 37, y2: 23 },
                Node::Region { x1: 0, y1: 0, x2: 37, y2: 23, background_color: Color::Transparent },
                Node::RegionPercent {
                    x1: 0.0,
                    y1: 0.0,
                    x2: 100.0,
                    y2: 100.0,
                    background_color: Color::Transparent,
                },
                Node::Crop { x1: 0, y1: 0, x2: 37, y2: 23 },
            ],
        ),
        (
            "l5_noop_resample_cascade_x5",
            FixtureId::AlphaStressDirtyRgbPng,
            vec![
                Node::Resample2D {
                    w: 37,
                    h: 23,
                    hints: hints_basic(None, None, Some(ResampleWhen::SizeDiffers), None, None),
                },
                Node::Resample2D {
                    w: 37,
                    h: 23,
                    hints: hints_basic(
                        None,
                        None,
                        Some(ResampleWhen::SizeDiffersOrSharpeningRequested),
                        Some(15.0),
                        Some(SharpenWhen::Downscaling),
                    ),
                },
                Node::ApplyOrientation { flag: 1 },
                Node::Resample2D {
                    w: 37,
                    h: 23,
                    hints: hints_basic(
                        None,
                        None,
                        Some(ResampleWhen::SizeDiffersOrSharpeningRequested),
                        Some(15.0),
                        Some(SharpenWhen::Upscaling),
                    ),
                },
                Node::Resample2D {
                    w: 37,
                    h: 23,
                    hints: hints_basic(
                        None,
                        None,
                        Some(ResampleWhen::SizeDiffersOrSharpeningRequested),
                        Some(15.0),
                        Some(SharpenWhen::SizeDiffers),
                    ),
                },
                Node::Resample2D {
                    w: 37,
                    h: 23,
                    hints: hints_basic(None, None, Some(ResampleWhen::SizeDiffers), None, None),
                },
            ],
        ),
        (
            "l5_noop_constrain_within_and_larger_than",
            FixtureId::AlphaStressDirtyRgbPng,
            vec![
                Node::Constrain(Constraint {
                    mode: ConstraintMode::Within,
                    w: Some(100),
                    h: Some(100),
                    hints: None,
                    gravity: None,
                    canvas_color: None,
                }),
                Node::Constrain(Constraint {
                    mode: ConstraintMode::LargerThan,
                    w: Some(10),
                    h: Some(10),
                    hints: None,
                    gravity: None,
                    canvas_color: None,
                }),
                Node::Constrain(Constraint {
                    mode: ConstraintMode::WithinCrop,
                    w: Some(100),
                    h: Some(100),
                    hints: None,
                    gravity: Some(ConstraintGravity::Center),
                    canvas_color: None,
                }),
                Node::Constrain(Constraint {
                    mode: ConstraintMode::WithinPad,
                    w: Some(100),
                    h: Some(100),
                    hints: None,
                    gravity: Some(ConstraintGravity::Center),
                    canvas_color: None,
                }),
            ],
        ),
        (
            "l5_noop_double_enable_transparency_on_jpeg",
            FixtureId::QuadRgbOpaqueJpg,
            vec![
                Node::ColorFilterSrgb(ColorFilterSrgb::Alpha(1.0)),
                Node::ColorFilterSrgb(ColorFilterSrgb::Alpha(1.0)),
                Node::RoundImageCorners {
                    radius: RoundCornersMode::Pixels(0.0),
                    background_color: Color::Transparent,
                },
            ],
        ),
    ];

    for (name, fix, ops) in noop_chains {
        let mut steps = Vec::with_capacity(ops.len() + 2);
        steps.push(Node::Decode { io_id: 0, commands: None });
        steps.extend(ops);
        steps.push(Node::Encode { io_id: 1, preset: lodepng_fast() });
        out.push(GraphCase {
            name: name.to_owned(),
            category: CaseCategory::ExactPixels,
            inputs: vec![(0, fix)],
            output_ids: vec![1],
            framewise: Framewise::Steps(steps),
            supports_raw_capture: true,
        });
    }

    // 4 consecutive degenerate watermarks that all collapse via delete_node_and_snap_together
    out.push(GraphCase {
        name: "l5_noop_degenerate_watermarks_cascade".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng), (2, FixtureId::TinyWatermarkBadgePng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Watermark(Watermark {
                io_id: 2,
                gravity: Some(ConstraintGravity::Center),
                fit_box: None,
                fit_mode: Some(WatermarkConstraintMode::Within),
                min_canvas_width: Some(999),
                min_canvas_height: None,
                opacity: Some(1.0),
                hints: None,
            }),
            Node::Watermark(Watermark {
                io_id: 2,
                gravity: Some(ConstraintGravity::Center),
                fit_box: Some(WatermarkConstraintBox::ImageMargins {
                    left: 20,
                    top: 0,
                    right: 20,
                    bottom: 0,
                }),
                fit_mode: Some(WatermarkConstraintMode::Within),
                min_canvas_width: None,
                min_canvas_height: None,
                opacity: Some(1.0),
                hints: None,
            }),
            Node::Watermark(Watermark {
                io_id: 2,
                gravity: Some(ConstraintGravity::Center),
                fit_box: Some(WatermarkConstraintBox::CanvasMargins {
                    left: 0,
                    top: 15,
                    right: 0,
                    bottom: 15,
                }),
                fit_mode: Some(WatermarkConstraintMode::Within),
                min_canvas_width: None,
                min_canvas_height: None,
                opacity: Some(1.0),
                hints: None,
            }),
            Node::Watermark(Watermark {
                io_id: 2,
                gravity: Some(ConstraintGravity::Center),
                fit_box: Some(WatermarkConstraintBox::ImagePercentage {
                    x1: 60.0,
                    y1: 10.0,
                    x2: 40.0,
                    y2: 90.0,
                }),
                fit_mode: Some(WatermarkConstraintMode::Within),
                min_canvas_width: None,
                min_canvas_height: None,
                opacity: Some(1.0),
                hints: None,
            }),
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });

    // 5D. Completely overwritten, dead-upstream, and disconnected-subgraph graphs
    out.push(GraphCase {
        name: "l5_dead_region_positive_oob_disconnects_chain".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::FlipH,
            Node::ColorFilterSrgb(ColorFilterSrgb::Invert),
            Node::Resample2D { w: 19, h: 13, hints: None },
            Node::Region {
                x1: 50,
                y1: 50,
                x2: 71,
                y2: 65,
                background_color: hex_color("FF2080FF"),
            },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l5_dead_region_negative_oob_disconnects_chain".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Rotate90,
            Node::ColorFilterSrgb(ColorFilterSrgb::Sepia),
            Node::Region {
                x1: -30,
                y1: -25,
                x2: -10,
                y2: -8,
                background_color: hex_color("10C0A080"),
            },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l5_dead_overwritten_by_full_fill_rect".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Resample2D { w: 25, h: 19, hints: None },
            Node::ColorFilterSrgb(ColorFilterSrgb::Invert),
            Node::FillRect { x1: 0, y1: 0, x2: 25, y2: 19, color: hex_color("336699CC") },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l5_dead_overwritten_by_copy_rect_full".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (
                    1,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 37,
                        h: 23,
                        color: hex_color("FF00FFFF"),
                    },
                ),
                (2, Node::FillRect { x1: 0, y1: 0, x2: 37, y2: 23, color: hex_color("00FF0080") }),
                (3, Node::CopyRectToCanvas { from_x: 0, from_y: 0, w: 37, h: 23, x: 0, y: 0 }),
                (4, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![
                (1, 2, EdgeKind::Input),
                (0, 3, EdgeKind::Input),
                (2, 3, EdgeKind::Canvas),
                (3, 4, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l5_dead_overwritten_by_draw_image_exact_opaque".to_owned(),
        category: CaseCategory::ResampleComposite,
        inputs: vec![(0, FixtureId::QuadRgbOpaqueJpg)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (
                    1,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 37,
                        h: 23,
                        color: hex_color("FF00FFFF"),
                    },
                ),
                (2, Node::FillRect { x1: 2, y1: 2, x2: 30, y2: 20, color: hex_color("00FF0080") }),
                (
                    3,
                    Node::DrawImageExact {
                        x: 0,
                        y: 0,
                        w: 37,
                        h: 23,
                        blend: Some(CompositingMode::Overwrite),
                        hints: hints_basic(Some(ScalingFloatspace::Linear), None, None, None, None),
                    },
                ),
                (4, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![
                (1, 2, EdgeKind::Input),
                (0, 3, EdgeKind::Input),
                (2, 3, EdgeKind::Canvas),
                (3, 4, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l5_dead_unreferenced_leaf_branch".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                // Live branch
                (1, Node::Rotate90),
                (2, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                // Dead unencoded branch (still executes & frees bitmaps cleanly)
                (3, Node::FlipV),
                (4, Node::ColorFilterSrgb(ColorFilterSrgb::Invert)),
                (5, Node::Resample2D { w: 11, h: 7, hints: None }),
            ],
            vec![
                (0, 1, EdgeKind::Input),
                (1, 2, EdgeKind::Input),
                (0, 3, EdgeKind::Input),
                (3, 4, EdgeKind::Input),
                (4, 5, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l5_dead_disconnected_canvas_island".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                // Live component
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::FlipH),
                (2, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                // Completely disconnected island
                (
                    10,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 15,
                        h: 11,
                        color: hex_color("FF0000FF"),
                    },
                ),
                (11, Node::FillRect { x1: 1, y1: 1, x2: 10, y2: 8, color: hex_color("00FF00FF") }),
            ],
            vec![(0, 1, EdgeKind::Input), (1, 2, EdgeKind::Input), (10, 11, EdgeKind::Input)],
        ),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l5_dead_multiple_unused_decodes".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![
            (0, FixtureId::AlphaStressDirtyRgbPng),
            (1, FixtureId::QuadRgbOpaqueJpg),
            (2, FixtureId::AlphaOverlayPerpPng),
        ],
        output_ids: vec![10],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::Encode { io_id: 10, preset: lodepng_fast() }),
                (2, Node::Decode { io_id: 1, commands: None }),
                (3, Node::FlipV),
                (4, Node::Decode { io_id: 2, commands: None }),
                (5, Node::Resample2D { w: 10, h: 10, hints: None }),
            ],
            vec![(0, 1, EdgeKind::Input), (2, 3, EdgeKind::Input), (4, 5, EdgeKind::Input)],
        ),
        supports_raw_capture: true,
    });

    // 5E. Deep graph-rewrite, MutProtect, multi-pass InvalidateGraph, & remaining ConstraintModes
    out.push(GraphCase {
        name: "l5_collapse_fanout_multi_outgoing".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1, 2, 3],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::ApplyOrientation { flag: 1 }),
                (2, Node::FlipH),
                (3, Node::FlipV),
                (4, Node::Rotate90),
                (5, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                (6, Node::Encode { io_id: 2, preset: lodepng_fast() }),
                (7, Node::Encode { io_id: 3, preset: lodepng_fast() }),
            ],
            vec![
                (0, 1, EdgeKind::Input),
                (1, 2, EdgeKind::Input),
                (1, 3, EdgeKind::Input),
                (1, 4, EdgeKind::Input),
                (2, 5, EdgeKind::Input),
                (3, 6, EdgeKind::Input),
                (4, 7, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_collapse_on_canvas_edge".to_owned(),
        category: CaseCategory::ResampleComposite,
        inputs: vec![(0, FixtureId::AlphaOverlayPerpPng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (
                    1,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 31,
                        h: 21,
                        color: hex_color("FF00FFFF"),
                    },
                ),
                (2, Node::ApplyOrientation { flag: 1 }),
                (
                    3,
                    Node::DrawImageExact {
                        x: 3,
                        y: 2,
                        w: 23,
                        h: 15,
                        blend: Some(CompositingMode::Compose),
                        hints: hints_basic(Some(ScalingFloatspace::Linear), None, None, None, None),
                    },
                ),
                (4, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![
                (1, 2, EdgeKind::Input),
                (0, 3, EdgeKind::Input),
                (2, 3, EdgeKind::Canvas),
                (3, 4, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l5_collapse_noop_resample_on_canvas_edge".to_owned(),
        category: CaseCategory::ResampleComposite,
        inputs: vec![(0, FixtureId::AlphaOverlayPerpPng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (
                    1,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 31,
                        h: 21,
                        color: Color::Transparent,
                    },
                ),
                (
                    2,
                    Node::Resample2D {
                        w: 31,
                        h: 21,
                        hints: hints_basic(None, None, Some(ResampleWhen::SizeDiffers), None, None),
                    },
                ),
                (
                    3,
                    Node::DrawImageExact {
                        x: 3,
                        y: 2,
                        w: 23,
                        h: 15,
                        blend: Some(CompositingMode::Compose),
                        hints: hints_basic(Some(ScalingFloatspace::Linear), None, None, None, None),
                    },
                ),
                (4, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![
                (1, 2, EdgeKind::Input),
                (0, 3, EdgeKind::Input),
                (2, 3, EdgeKind::Canvas),
                (3, 4, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: true,
    });

    // All 6 MutProtect-wrapped nodes simultaneously fanning out from 1 Decode + 7th untouched output
    out.push(GraphCase {
        name: "l5_mutprotect_all_6_simultaneous_fanout".to_owned(),
        category: CaseCategory::DagOwnership,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1, 2, 3, 4, 5, 6, 7],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::Crop { x1: 3, y1: 2, x2: 29, y2: 19 }),
                (2, Node::FlipH),
                (3, Node::FlipV),
                (
                    4,
                    Node::ColorMatrixSrgb {
                        matrix: [
                            [0.7, 0.3, 0.0, 0.0, 0.0],
                            [0.0, 0.8, 0.2, 0.0, 0.0],
                            [0.2, 0.0, 0.8, 0.0, 0.0],
                            [0.0, 0.0, 0.0, 0.9, 0.0],
                            [0.0, 0.0, 0.0, 0.0, 1.0],
                        ],
                    },
                ),
                (
                    5,
                    Node::RoundImageCorners {
                        radius: RoundCornersMode::Percentage(20.0),
                        background_color: Color::Transparent,
                    },
                ),
                (6, Node::WhiteBalanceHistogramAreaThresholdSrgb { threshold: Some(0.05) }),
                (11, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                (12, Node::Encode { io_id: 2, preset: lodepng_fast() }),
                (13, Node::Encode { io_id: 3, preset: lodepng_fast() }),
                (14, Node::Encode { io_id: 4, preset: lodepng_fast() }),
                (15, Node::Encode { io_id: 5, preset: lodepng_fast() }),
                (16, Node::Encode { io_id: 6, preset: lodepng_fast() }),
                (17, Node::Encode { io_id: 7, preset: lodepng_fast() }),
            ],
            vec![
                (0, 1, EdgeKind::Input),
                (0, 2, EdgeKind::Input),
                (0, 3, EdgeKind::Input),
                (0, 4, EdgeKind::Input),
                (0, 5, EdgeKind::Input),
                (0, 6, EdgeKind::Input),
                (0, 17, EdgeKind::Input),
                (1, 11, EdgeKind::Input),
                (2, 12, EdgeKind::Input),
                (3, 13, EdgeKind::Input),
                (4, 14, EdgeKind::Input),
                (5, 15, EdgeKind::Input),
                (6, 16, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: false,
    });

    // Multi-pass InvalidateGraph cases
    out.push(GraphCase {
        name: "l5_multipass_chained_command_strings".to_owned(),
        category: CaseCategory::ServerCommandString,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::CommandString {
                kind: CommandStringKind::ImageResizer4,
                value: "srotate=90&crop=2,2,20,30".to_owned(),
                decode: Some(0),
                encode: None,
                watermarks: None,
            },
            Node::CommandString {
                kind: CommandStringKind::ImageResizer4,
                value: "w=24&h=24&mode=pad&bgcolor=204060&format=png".to_owned(),
                decode: None,
                encode: Some(1),
                watermarks: None,
            },
        ]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_multipass_crop_whitespace_into_command_string".to_owned(),
        category: CaseCategory::ServerCommandString,
        inputs: vec![(0, FixtureId::TrimWhitespaceAsymPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::CropWhitespace { threshold: 20, percent_padding: 0.0 },
            Node::CommandString {
                kind: CommandStringKind::ImageResizer4,
                value: "w=20&h=20&mode=pad&bgcolor=112233&format=png".to_owned(),
                decode: None,
                encode: Some(1),
                watermarks: None,
            },
        ]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_multipass_trim_expand_white_trim_again".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::TrimWhitespaceAsymPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::CropWhitespace { threshold: 20, percent_padding: 0.0 },
            Node::ExpandCanvas {
                left: 7,
                top: 5,
                right: 9,
                bottom: 4,
                color: hex_color("FFFFFFFF"),
            },
            Node::CropWhitespace { threshold: 20, percent_padding: 0.0 },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });

    out.push(GraphCase {
        name: "l5_multipass_command_string_empty_then_encode".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::CommandString {
                kind: CommandStringKind::ImageResizer4,
                value: String::new(),
                decode: Some(0),
                encode: None,
                watermarks: None,
            },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: false,
    });

    // Nested crop/expand/region offset cascade
    out.push(GraphCase {
        name: "l5_cascade_nested_crop_expand_region_offsets".to_owned(),
        category: CaseCategory::ExactPixels,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::ExpandCanvas {
                left: 3,
                top: 2,
                right: 4,
                bottom: 5,
                color: hex_color("FF008899"),
            },
            Node::Crop { x1: 2, y1: 1, x2: 40, y2: 26 },
            Node::Region {
                x1: -3,
                y1: -2,
                x2: 41,
                y2: 27,
                background_color: hex_color("10E0A066"),
            },
            Node::Crop { x1: 1, y1: 1, x2: 42, y2: 28 },
            Node::ExpandCanvas { left: 2, top: 3, right: 1, bottom: 2, color: Color::Transparent },
            Node::Region { x1: 4, y1: 2, x2: 36, y2: 24, background_color: Color::Black },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });

    // Resize ping-pong + trailing SizeDiffers no-op collapse
    out.push(GraphCase {
        name: "l5_cascade_resize_pingpong".to_owned(),
        category: CaseCategory::ResampleComposite,
        inputs: vec![(0, FixtureId::AlphaStressDirtyRgbPng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Resample2D {
                w: 53,
                h: 35,
                hints: hints_basic(
                    Some(ScalingFloatspace::Linear),
                    None,
                    Some(ResampleWhen::Always),
                    None,
                    None,
                ),
            },
            Node::Resample2D {
                w: 13,
                h: 9,
                hints: hints_basic(
                    Some(ScalingFloatspace::Srgb),
                    None,
                    Some(ResampleWhen::Always),
                    None,
                    None,
                ),
            },
            Node::Resample2D {
                w: 29,
                h: 19,
                hints: hints_basic(
                    Some(ScalingFloatspace::Linear),
                    None,
                    Some(ResampleWhen::Always),
                    None,
                    None,
                ),
            },
            Node::Resample2D {
                w: 29,
                h: 19,
                hints: hints_basic(None, None, Some(ResampleWhen::SizeDiffers), None, None),
            },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: true,
    });

    // Remaining ConstraintMode variants not yet covered individually in Layer 3
    let constrain_cases: Vec<(&str, FixtureId, Constraint, CaseCategory)> = vec![
        (
            "l5_constrain_within_pad",
            FixtureId::AlphaStressDirtyRgbPng,
            Constraint {
                mode: ConstraintMode::WithinPad,
                w: Some(24),
                h: Some(24),
                hints: None,
                gravity: Some(ConstraintGravity::Center),
                canvas_color: Some(hex_color("204080CC")),
            },
            CaseCategory::ResampleComposite,
        ),
        (
            "l5_constrain_fit_pad",
            FixtureId::AlphaOverlayPerpPng,
            Constraint {
                mode: ConstraintMode::FitPad,
                w: Some(40),
                h: Some(40),
                hints: None,
                gravity: Some(ConstraintGravity::Percentage { x: 25.0, y: 75.0 }),
                canvas_color: Some(hex_color("FF8800AA")),
            },
            CaseCategory::ResampleComposite,
        ),
        (
            "l5_constrain_larger_than",
            FixtureId::AlphaOverlayPerpPng,
            Constraint {
                mode: ConstraintMode::LargerThan,
                w: Some(40),
                h: Some(30),
                hints: None,
                gravity: None,
                canvas_color: None,
            },
            CaseCategory::ResampleComposite,
        ),
        (
            "l5_constrain_aspect_crop",
            FixtureId::AlphaStressDirtyRgbPng,
            Constraint {
                mode: ConstraintMode::AspectCrop,
                w: Some(1),
                h: Some(1),
                hints: None,
                gravity: Some(ConstraintGravity::Percentage { x: 30.0, y: 50.0 }),
                canvas_color: None,
            },
            CaseCategory::ExactPixels,
        ),
        (
            "l5_constrain_within_crop",
            FixtureId::AlphaStressDirtyRgbPng,
            Constraint {
                mode: ConstraintMode::WithinCrop,
                w: Some(20),
                h: Some(20),
                hints: None,
                gravity: Some(ConstraintGravity::Center),
                canvas_color: None,
            },
            CaseCategory::ResampleComposite,
        ),
        (
            "l5_constrain_fit",
            FixtureId::AlphaOverlayPerpPng,
            Constraint {
                mode: ConstraintMode::Fit,
                w: Some(44),
                h: Some(44),
                hints: None,
                gravity: None,
                canvas_color: None,
            },
            CaseCategory::ResampleComposite,
        ),
    ];

    for (name, fix, constraint, cat) in constrain_cases {
        out.push(GraphCase {
            name: name.to_owned(),
            category: cat,
            inputs: vec![(0, fix)],
            output_ids: vec![1],
            framewise: Framewise::Steps(vec![
                Node::Decode { io_id: 0, commands: None },
                Node::Constrain(constraint),
                Node::Encode { io_id: 1, preset: lodepng_fast() },
            ]),
            supports_raw_capture: true,
        });
    }

    // 5F. Graph-system invalid-topology & cycle negative cases
    out.push(GraphCase {
        name: "l5_err_graph_cycle".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::FlipH),
                (2, Node::FlipV),
                (3, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![
                (0, 1, EdgeKind::Input),
                (1, 2, EdgeKind::Input),
                (2, 1, EdgeKind::Input),
                (2, 3, EdgeKind::Input),
            ],
        ),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_err_encode_with_outgoing_edge".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::Encode { io_id: 1, preset: lodepng_fast() }),
                (2, Node::FlipH),
            ],
            vec![(0, 1, EdgeKind::Input), (1, 2, EdgeKind::Input)],
        ),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_err_decode_with_incoming_edge".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (
                    0,
                    Node::CreateCanvas {
                        format: PixelFormat::Bgra32,
                        w: 16,
                        h: 16,
                        color: Color::Black,
                    },
                ),
                (1, Node::Decode { io_id: 0, commands: None }),
                (2, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![(0, 1, EdgeKind::Input), (1, 2, EdgeKind::Input)],
        ),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_err_copy_rect_same_input_and_canvas".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: graph_from(
            vec![
                (0, Node::Decode { io_id: 0, commands: None }),
                (1, Node::CopyRectToCanvas { from_x: 0, from_y: 0, w: 10, h: 10, x: 2, y: 2 }),
                (2, Node::Encode { io_id: 1, preset: lodepng_fast() }),
            ],
            vec![(0, 1, EdgeKind::Input), (0, 1, EdgeKind::Canvas), (1, 2, EdgeKind::Input)],
        ),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_err_command_string_decode_with_parent".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::CommandString {
                kind: CommandStringKind::ImageResizer4,
                value: "w=20&format=png".to_owned(),
                decode: Some(0),
                encode: Some(1),
                watermarks: None,
            },
        ]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_err_command_string_no_decode_no_parent".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![Node::CommandString {
            kind: CommandStringKind::ImageResizer4,
            value: "w=20&format=png".to_owned(),
            decode: None,
            encode: Some(1),
            watermarks: None,
        }]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_err_crop_inverted_coords".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Crop { x1: 20, y1: 10, x2: 10, y2: 15 },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_err_region_inverted_coords".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Region { x1: 25, y1: 5, x2: 10, y2: 15, background_color: Color::Black },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: false,
    });

    out.push(GraphCase {
        name: "l5_err_region_percent_inverted_coords".to_owned(),
        category: CaseCategory::ExpectedError,
        inputs: vec![(0, FixtureId::QuadRgbOpaquePng)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::RegionPercent {
                x1: 80.0,
                y1: 10.0,
                x2: 20.0,
                y2: 90.0,
                background_color: Color::Black,
            },
            Node::Encode { io_id: 1, preset: lodepng_fast() },
        ]),
        supports_raw_capture: false,
    });
}

// ============================================================================
// Layer 6: Comprehensive Encoder Parameters x Representative Inputs matrix
// ============================================================================

fn push_enc_case(out: &mut Vec<GraphCase>, name: String, fix: FixtureId, preset: EncoderPreset) {
    out.push(GraphCase {
        name,
        category: CaseCategory::EncoderMatrix,
        inputs: vec![(0, fix)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![
            Node::Decode { io_id: 0, commands: None },
            Node::Encode { io_id: 1, preset },
        ]),
        supports_raw_capture: false,
    });
}

fn push_enc_cmd_case(out: &mut Vec<GraphCase>, name: String, fix: FixtureId, query: &str) {
    out.push(GraphCase {
        name,
        category: CaseCategory::EncoderMatrix,
        inputs: vec![(0, fix)],
        output_ids: vec![1],
        framewise: Framewise::Steps(vec![Node::CommandString {
            kind: CommandStringKind::ImageResizer4,
            value: query.to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: None,
        }]),
        supports_raw_capture: false,
    });
}

fn build_layer6_encoder_params_x_inputs(out: &mut Vec<GraphCase>) {
    let core3: [(&str, FixtureId); 3] = [
        ("photo", FixtureId::EncPhotoRichPng),
        ("alpha", FixtureId::EncAlphaMattePng),
        ("ui", FixtureId::EncUiGraphicsPng),
    ];
    let core4: [(&str, FixtureId); 4] = [
        ("photo", FixtureId::EncPhotoRichPng),
        ("alpha", FixtureId::EncAlphaMattePng),
        ("ui", FixtureId::EncUiGraphicsPng),
        ("gray", FixtureId::EncGrayscalePng),
    ];

    // 6A. LibjpegTurbo (quality x progressive x optimize_huffman x matte x defaults)
    let ljt_presets: Vec<(&str, EncoderPreset)> = vec![
        (
            "q30_base_nohuff",
            EncoderPreset::LibjpegTurbo {
                quality: Some(30),
                progressive: Some(false),
                optimize_huffman_coding: Some(false),
                matte: None,
            },
        ),
        (
            "q75_base_huff",
            EncoderPreset::LibjpegTurbo {
                quality: Some(75),
                progressive: Some(false),
                optimize_huffman_coding: Some(true),
                matte: None,
            },
        ),
        (
            "q90_prog_huff",
            EncoderPreset::LibjpegTurbo {
                quality: Some(90),
                progressive: Some(true),
                optimize_huffman_coding: Some(true),
                matte: None,
            },
        ),
        (
            "q100_base_huff",
            EncoderPreset::LibjpegTurbo {
                quality: Some(100),
                progressive: Some(false),
                optimize_huffman_coding: Some(true),
                matte: None,
            },
        ),
        (
            "q85_matte_magenta",
            EncoderPreset::LibjpegTurbo {
                quality: Some(85),
                progressive: Some(true),
                optimize_huffman_coding: Some(true),
                matte: Some(hex_color("FF20A0FF")),
            },
        ),
        (
            "default",
            EncoderPreset::LibjpegTurbo {
                quality: None,
                progressive: None,
                optimize_huffman_coding: None,
                matte: None,
            },
        ),
    ];
    for (p_name, preset) in &ljt_presets {
        for &(in_name, fix) in &core3 {
            push_enc_case(out, format!("l6_libjpeg_turbo_{p_name}_{in_name}"), fix, preset.clone());
        }
    }
    push_enc_case(
        out,
        "l6_libjpeg_turbo_q90_prog_huff_gray".to_owned(),
        FixtureId::EncGrayscalePng,
        ljt_presets[2].1.clone(),
    );

    // 6B. Mozjpeg (quality x progressive x matte x defaults)
    let moz_presets: Vec<(&str, EncoderPreset)> = vec![
        (
            "q40_base",
            EncoderPreset::Mozjpeg { quality: Some(40), progressive: Some(false), matte: None },
        ),
        (
            "q80_prog",
            EncoderPreset::Mozjpeg { quality: Some(80), progressive: Some(true), matte: None },
        ),
        (
            "q95_prog",
            EncoderPreset::Mozjpeg { quality: Some(95), progressive: Some(true), matte: None },
        ),
        (
            "q85_matte_navy",
            EncoderPreset::Mozjpeg {
                quality: Some(85),
                progressive: Some(true),
                matte: Some(hex_color("104080FF")),
            },
        ),
        ("default", EncoderPreset::Mozjpeg { quality: None, progressive: None, matte: None }),
    ];
    for (p_name, preset) in &moz_presets {
        for &(in_name, fix) in &core3 {
            push_enc_case(out, format!("l6_mozjpeg_{p_name}_{in_name}"), fix, preset.clone());
        }
    }
    push_enc_case(
        out,
        "l6_mozjpeg_q80_prog_gray".to_owned(),
        FixtureId::EncGrayscalePng,
        moz_presets[1].1.clone(),
    );

    // 6C. Libpng (depth Png32/Png24/None x matte x zlib_compression)
    let libpng_presets: Vec<(&str, EncoderPreset)> = vec![
        (
            "png32_z1",
            EncoderPreset::Libpng {
                depth: Some(PngBitDepth::Png32),
                matte: None,
                zlib_compression: Some(1),
            },
        ),
        (
            "png32_z9",
            EncoderPreset::Libpng {
                depth: Some(PngBitDepth::Png32),
                matte: None,
                zlib_compression: Some(9),
            },
        ),
        (
            "png24_z6",
            EncoderPreset::Libpng {
                depth: Some(PngBitDepth::Png24),
                matte: None,
                zlib_compression: Some(6),
            },
        ),
        (
            "png24_matte_orange",
            EncoderPreset::Libpng {
                depth: Some(PngBitDepth::Png24),
                matte: Some(hex_color("FF8020FF")),
                zlib_compression: Some(6),
            },
        ),
        ("default", EncoderPreset::Libpng { depth: None, matte: None, zlib_compression: None }),
    ];
    for (p_name, preset) in &libpng_presets {
        for &(in_name, fix) in &core3 {
            push_enc_case(out, format!("l6_libpng_{p_name}_{in_name}"), fix, preset.clone());
        }
    }
    push_enc_case(
        out,
        "l6_libpng_png32_z1_jpg".to_owned(),
        FixtureId::EncPhotoRichJpg,
        libpng_presets[0].1.clone(),
    );

    // 6D. Lodepng (maximum_deflate false/true/None)
    for (p_name, max_deflate) in [("fast", Some(false)), ("max", Some(true)), ("default", None)] {
        for &(in_name, fix) in &core4 {
            push_enc_case(
                out,
                format!("l6_lodepng_{p_name}_{in_name}"),
                fix,
                EncoderPreset::Lodepng { maximum_deflate: max_deflate },
            );
        }
    }

    // 6E. Pngquant (quality x minimum_quality x speed x maximum_deflate)
    let pq_presets: Vec<(&str, EncoderPreset)> = vec![
        (
            "q60_min30_s10",
            EncoderPreset::Pngquant {
                quality: Some(60),
                minimum_quality: Some(30),
                speed: Some(10),
                maximum_deflate: Some(false),
            },
        ),
        (
            "q85_min50_s4",
            EncoderPreset::Pngquant {
                quality: Some(85),
                minimum_quality: Some(50),
                speed: Some(4),
                maximum_deflate: Some(false),
            },
        ),
        (
            "q100_min80_s1_max",
            EncoderPreset::Pngquant {
                quality: Some(100),
                minimum_quality: Some(80),
                speed: Some(1),
                maximum_deflate: Some(true),
            },
        ),
        (
            "default",
            EncoderPreset::Pngquant {
                quality: None,
                minimum_quality: None,
                speed: None,
                maximum_deflate: None,
            },
        ),
    ];
    for (p_name, preset) in &pq_presets {
        for &(in_name, fix) in &core3 {
            push_enc_case(out, format!("l6_pngquant_{p_name}_{in_name}"), fix, preset.clone());
        }
    }

    // 6F. WebPLossy & WebPLossless
    for (q_name, q) in [("q30", 30.0f32), ("q75", 75.0), ("q95", 95.0)] {
        for &(in_name, fix) in &core4 {
            push_enc_case(
                out,
                format!("l6_webp_lossy_{q_name}_{in_name}"),
                fix,
                EncoderPreset::WebPLossy { quality: q },
            );
        }
    }
    for &(in_name, fix) in &core4 {
        push_enc_case(out, format!("l6_webp_lossless_{in_name}"), fix, EncoderPreset::WebPLossless);
    }

    // 6G. Gif (still + animated)
    for &(in_name, fix) in &[
        ("photo", FixtureId::EncPhotoRichPng),
        ("alpha", FixtureId::EncAlphaMattePng),
        ("ui", FixtureId::EncUiGraphicsPng),
        ("anim_gif", FixtureId::Animated2FrameGif),
    ] {
        push_enc_case(out, format!("l6_gif_{in_name}"), fix, EncoderPreset::Gif);
    }

    // 6H. EncoderPreset::Format x EncoderHints x QualityProfile x BoolKeep x matte x AllowedFormats
    let empty_hints =
        EncoderHints { jxl: None, webp: None, jpeg: None, png: None, avif: None, gif: None };

    // Format::Jpeg styles + quality_profile + dpr + progressive override + matte
    let fmt_jpeg_specs: Vec<(&str, FixtureId, EncoderPreset)> = vec![
        (
            "style_default_q80_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Jpeg,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    jpeg: Some(JpegEncoderHints {
                        quality: Some(80.0),
                        progressive: Some(true),
                        mimic: Some(JpegEncoderStyle::Default),
                    }),
                    ..empty_hints
                }),
            },
        ),
        (
            "style_mozjpeg_q80_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Jpeg,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    jpeg: Some(JpegEncoderHints {
                        quality: Some(80.0),
                        progressive: Some(true),
                        mimic: Some(JpegEncoderStyle::Mozjpeg),
                    }),
                    ..empty_hints
                }),
            },
        ),
        (
            "style_jpegli_q80_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Jpeg,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    jpeg: Some(JpegEncoderHints {
                        quality: Some(80.0),
                        progressive: Some(true),
                        mimic: Some(JpegEncoderStyle::Jpegli),
                    }),
                    ..empty_hints
                }),
            },
        ),
        (
            "style_ljt_q80_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Jpeg,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    jpeg: Some(JpegEncoderHints {
                        quality: Some(80.0),
                        progressive: Some(false),
                        mimic: Some(JpegEncoderStyle::LibjpegTurbo),
                    }),
                    ..empty_hints
                }),
            },
        ),
        (
            "allow_noprog_override_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Jpeg,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::jpeg(Some(false), None)),
                encoder_hints: Some(EncoderHints {
                    jpeg: Some(JpegEncoderHints {
                        quality: Some(85.0),
                        progressive: Some(true),
                        mimic: Some(JpegEncoderStyle::Mozjpeg),
                    }),
                    ..empty_hints
                }),
            },
        ),
        (
            "qp_low_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Jpeg,
                quality_profile: Some(QualityProfile::Low),
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
        (
            "qp_good_dpr1_5_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Jpeg,
                quality_profile: Some(QualityProfile::Good),
                quality_profile_dpr: Some(1.5),
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
        (
            "qp_high_alpha_matte",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Format {
                format: OutputImageFormat::Jpeg,
                quality_profile: Some(QualityProfile::High),
                quality_profile_dpr: None,
                matte: Some(hex_color("2060A0FF")),
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
        (
            "qp_pct65_ui",
            FixtureId::EncUiGraphicsPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Jpg,
                quality_profile: Some(QualityProfile::Percent(65.0)),
                quality_profile_dpr: Some(2.0),
                matte: Some(hex_color("FFFFFFFF")),
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
    ];
    for (suffix, fix, preset) in fmt_jpeg_specs {
        push_enc_case(out, format!("l6_format_jpeg_{suffix}"), fix, preset);
    }

    // Format::Png styles + lossless BoolKeep + quality_profile + matte
    let fmt_png_specs: Vec<(&str, FixtureId, EncoderPreset)> = vec![
        (
            "lossless_true_alpha",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Format {
                format: OutputImageFormat::Png,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: Some(BoolKeep::True),
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
        (
            "libpng_max_ui",
            FixtureId::EncUiGraphicsPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Png,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    png: Some(PngEncoderHints {
                        quality: None,
                        min_quality: None,
                        quantization_speed: None,
                        mimic: Some(PngEncoderStyle::Libpng),
                        hint_max_deflate: Some(true),
                        lossless: None,
                    }),
                    ..empty_hints
                }),
            },
        ),
        (
            "lodepng_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Png,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    png: Some(PngEncoderHints {
                        quality: None,
                        min_quality: None,
                        quantization_speed: None,
                        mimic: Some(PngEncoderStyle::Lodepng),
                        hint_max_deflate: Some(false),
                        lossless: Some(BoolKeep::True),
                    }),
                    ..empty_hints
                }),
            },
        ),
        (
            "pngquant_q75_min40_s4_alpha",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Format {
                format: OutputImageFormat::Png,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: Some(BoolKeep::False),
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    png: Some(PngEncoderHints {
                        quality: Some(75.0),
                        min_quality: Some(40.0),
                        quantization_speed: Some(4),
                        mimic: Some(PngEncoderStyle::Pngquant),
                        hint_max_deflate: Some(true),
                        lossless: Some(BoolKeep::False),
                    }),
                    ..empty_hints
                }),
            },
        ),
        (
            "qp_good_ui",
            FixtureId::EncUiGraphicsPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Png,
                quality_profile: Some(QualityProfile::Good),
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
        (
            "qp_medium_alpha_matte",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Format {
                format: OutputImageFormat::Png,
                quality_profile: Some(QualityProfile::Medium),
                quality_profile_dpr: None,
                matte: Some(hex_color("304050FF")),
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
        (
            "lossless_keep_jpg",
            FixtureId::EncPhotoRichJpg,
            EncoderPreset::Format {
                format: OutputImageFormat::Png,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: Some(BoolKeep::Keep),
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    png: Some(PngEncoderHints {
                        quality: Some(80.0),
                        min_quality: Some(50.0),
                        quantization_speed: Some(4),
                        mimic: Some(PngEncoderStyle::Default),
                        hint_max_deflate: None,
                        lossless: Some(BoolKeep::Keep),
                    }),
                    ..empty_hints
                }),
            },
        ),
    ];
    for (suffix, fix, preset) in fmt_png_specs {
        push_enc_case(out, format!("l6_format_png_{suffix}"), fix, preset);
    }

    // Format::Webp lossless/lossy/hints/quality_profile/matte
    let fmt_webp_specs: Vec<(&str, FixtureId, EncoderPreset)> = vec![
        (
            "lossless_true_alpha",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Format {
                format: OutputImageFormat::Webp,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: Some(BoolKeep::True),
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
        (
            "lossless_hint_ui",
            FixtureId::EncUiGraphicsPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Webp,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    webp: Some(WebpEncoderHints { quality: None, lossless: Some(BoolKeep::True) }),
                    ..empty_hints
                }),
            },
        ),
        (
            "lossy_q50_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Webp,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: Some(BoolKeep::False),
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    webp: Some(WebpEncoderHints {
                        quality: Some(50.0),
                        lossless: Some(BoolKeep::False),
                    }),
                    ..empty_hints
                }),
            },
        ),
        (
            "lossy_q85_alpha_matte",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Format {
                format: OutputImageFormat::Webp,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: Some(hex_color("401080FF")),
                lossless: Some(BoolKeep::False),
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints {
                    webp: Some(WebpEncoderHints { quality: Some(85.0), lossless: None }),
                    ..empty_hints
                }),
            },
        ),
        (
            "qp_good_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Format {
                format: OutputImageFormat::Webp,
                quality_profile: Some(QualityProfile::Good),
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
        (
            "qp_high_alpha",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Format {
                format: OutputImageFormat::Webp,
                quality_profile: Some(QualityProfile::High),
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
        (
            "lossless_keep_jpg",
            FixtureId::EncPhotoRichJpg,
            EncoderPreset::Format {
                format: OutputImageFormat::Webp,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: Some(BoolKeep::Keep),
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        ),
    ];
    for (suffix, fix, preset) in fmt_webp_specs {
        push_enc_case(out, format!("l6_format_webp_{suffix}"), fix, preset);
    }

    // Format::Gif & Format::Keep
    for &(in_name, fix) in &[
        ("alpha", FixtureId::EncAlphaMattePng),
        ("ui", FixtureId::EncUiGraphicsPng),
        ("anim_gif", FixtureId::Animated2FrameGif),
    ] {
        push_enc_case(
            out,
            format!("l6_format_gif_{in_name}"),
            fix,
            EncoderPreset::Format {
                format: OutputImageFormat::Gif,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: Some(EncoderHints { gif: Some(GifEncoderHints {}), ..empty_hints }),
            },
        );
    }
    for &(in_name, fix) in &[
        ("png", FixtureId::EncPhotoRichPng),
        ("jpg", FixtureId::EncPhotoRichJpg),
        ("anim_gif", FixtureId::Animated2FrameGif),
    ] {
        push_enc_case(
            out,
            format!("l6_format_keep_{in_name}"),
            fix,
            EncoderPreset::Format {
                format: OutputImageFormat::Keep,
                quality_profile: Some(QualityProfile::High),
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        );
    }

    // Format::Avif & Format::Jxl (HEAD zen-codecs modern formats)
    for (qp_name, qp, lossless) in [
        ("qp_medium", Some(QualityProfile::Medium), None),
        ("qp_good", Some(QualityProfile::Good), None),
        ("qp_high", Some(QualityProfile::High), None),
    ] {
        for &(in_name, fix) in &core3 {
            push_enc_case(
                out,
                format!("l6_format_avif_{qp_name}_{in_name}"),
                fix,
                EncoderPreset::Format {
                    format: OutputImageFormat::Avif,
                    quality_profile: qp,
                    quality_profile_dpr: None,
                    matte: None,
                    lossless,
                    allow: Some(AllowedFormats::all()),
                    encoder_hints: None,
                },
            );
            push_enc_case(
                out,
                format!("l6_format_jxl_{qp_name}_{in_name}"),
                fix,
                EncoderPreset::Format {
                    format: OutputImageFormat::Jxl,
                    quality_profile: qp,
                    quality_profile_dpr: None,
                    matte: None,
                    lossless,
                    allow: Some(AllowedFormats::all()),
                    encoder_hints: None,
                },
            );
        }
    }
    push_enc_case(
        out,
        "l6_format_avif_matte_alpha".to_owned(),
        FixtureId::EncAlphaMattePng,
        EncoderPreset::Format {
            format: OutputImageFormat::Avif,
            quality_profile: Some(QualityProfile::Good),
            quality_profile_dpr: None,
            matte: Some(hex_color("105090FF")),
            lossless: None,
            allow: Some(AllowedFormats::all()),
            encoder_hints: None,
        },
    );
    for &(in_name, fix) in
        &[("photo", FixtureId::EncPhotoRichPng), ("alpha", FixtureId::EncAlphaMattePng)]
    {
        push_enc_case(
            out,
            format!("l6_format_jxl_lossless_{in_name}"),
            fix,
            EncoderPreset::Format {
                format: OutputImageFormat::Jxl,
                quality_profile: Some(QualityProfile::Lossless),
                quality_profile_dpr: None,
                matte: None,
                lossless: Some(BoolKeep::True),
                allow: Some(AllowedFormats::all()),
                encoder_hints: None,
            },
        );
    }

    // 6I. EncoderPreset::Auto (QualityProfile x AllowedFormats x BoolKeep x dpr x inputs)
    let auto_specs: Vec<(&str, FixtureId, EncoderPreset)> = vec![
        (
            "lowest_websafe_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::Lowest,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::web_safe()),
            },
        ),
        (
            "low_modern_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::Low,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::modern_web_safe()),
            },
        ),
        (
            "medlow_modern_alpha",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::MediumLow,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::modern_web_safe()),
            },
        ),
        (
            "medium_websafe_alpha",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::Medium,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::web_safe()),
            },
        ),
        (
            "good_modern_dpr2_photo",
            FixtureId::EncPhotoRichPng,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::Good,
                quality_profile_dpr: Some(2.0),
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::modern_web_safe()),
            },
        ),
        (
            "high_websafe_jpg",
            FixtureId::EncPhotoRichJpg,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::High,
                quality_profile_dpr: None,
                matte: None,
                lossless: Some(BoolKeep::Keep),
                allow: Some(AllowedFormats::web_safe()),
            },
        ),
        (
            "highest_modern_ui",
            FixtureId::EncUiGraphicsPng,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::Highest,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::modern_web_safe()),
            },
        ),
        (
            "lossless_modern_alpha",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::Lossless,
                quality_profile_dpr: None,
                matte: None,
                lossless: Some(BoolKeep::True),
                allow: Some(AllowedFormats::modern_web_safe()),
            },
        ),
        (
            "pct72_png_only_ui",
            FixtureId::EncUiGraphicsPng,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::Percent(72.0),
                quality_profile_dpr: None,
                matte: None,
                lossless: Some(BoolKeep::False),
                allow: Some(AllowedFormats::png()),
            },
        ),
        (
            "good_jpeg_only_alpha_matte",
            FixtureId::EncAlphaMattePng,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::Good,
                quality_profile_dpr: None,
                matte: Some(hex_color("E0F0FFFF")),
                lossless: None,
                allow: Some(AllowedFormats::jpeg(Some(true), None)),
            },
        ),
        (
            "good_webp_only_gray",
            FixtureId::EncGrayscalePng,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::Good,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::webp()),
            },
        ),
        (
            "high_websafe_anim_gif",
            FixtureId::Animated2FrameGif,
            EncoderPreset::Auto {
                quality_profile: QualityProfile::High,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: Some(AllowedFormats::web_safe()),
            },
        ),
    ];
    for (suffix, fix, preset) in auto_specs {
        push_enc_case(out, format!("l6_auto_{suffix}"), fix, preset);
    }

    // 6J. RIAPI CommandString encoder parameters x inputs
    let cmd_enc_specs: Vec<(&str, FixtureId, &str)> = vec![
        ("jpg_q40_photo", FixtureId::EncPhotoRichPng, "format=jpg&quality=40"),
        (
            "jpg_q90_prog_photo",
            FixtureId::EncPhotoRichPng,
            "format=jpg&quality=90&jpg.progressive=true",
        ),
        ("jpg_jpegli_q80_photo", FixtureId::EncPhotoRichPng, "format=jpg&jpeg.li=true&quality=80"),
        ("jpg_bgcolor_alpha", FixtureId::EncAlphaMattePng, "format=jpg&quality=85&bgcolor=204080"),
        (
            "png_quant_q75_s4_alpha",
            FixtureId::EncAlphaMattePng,
            "format=png&png.quality=75&png.min_quality=40&png.speed=4",
        ),
        (
            "png_libpng_max_ui",
            FixtureId::EncUiGraphicsPng,
            "format=png&png.libpng=true&png.max_deflate=true",
        ),
        (
            "png_lossy_q60_photo",
            FixtureId::EncPhotoRichPng,
            "format=png&png.lossless=false&png.quality=60",
        ),
        ("png_lossless_alpha", FixtureId::EncAlphaMattePng, "format=png&lossless=true"),
        ("webp_q60_photo", FixtureId::EncPhotoRichPng, "format=webp&webp.quality=60"),
        ("webp_lossless_alpha", FixtureId::EncAlphaMattePng, "format=webp&webp.lossless=true"),
        (
            "webp_q85_bgcolor_alpha",
            FixtureId::EncAlphaMattePng,
            "format=webp&quality=85&bgcolor=FF0088",
        ),
        ("gif_ui", FixtureId::EncUiGraphicsPng, "format=gif"),
        ("avif_qp_good_photo", FixtureId::EncPhotoRichPng, "format=avif&qp=good"),
        ("jxl_qp_high_photo", FixtureId::EncPhotoRichPng, "format=jxl&qp=high"),
        ("jxl_lossless_alpha", FixtureId::EncAlphaMattePng, "format=jxl&lossless=true"),
        ("qp_low_webp_photo", FixtureId::EncPhotoRichPng, "qp=low&accept.webp=true"),
        (
            "qp_good_dpr2_webp_alpha",
            FixtureId::EncAlphaMattePng,
            "qp=good&qp.dpr=2&accept.webp=true",
        ),
        ("qp_high_keep_jpg", FixtureId::EncPhotoRichJpg, "qp=high&lossless=keep"),
    ];
    for (suffix, fix, query) in cmd_enc_specs {
        push_enc_cmd_case(out, format!("l6_cmd_{suffix}"), fix, query);
    }
}
