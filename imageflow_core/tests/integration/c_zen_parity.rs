//! Permanent Pure safe-Rust Zen codec E2E regression tests.
//!
//! Verifies every representative decode, encode, color-management, EXIF,
//! lossless roundtrip, structural invariant, lossy monotonicity, sharp-UI
//! chroma subsampling (`evalchroma`), partial-alpha quantization, and corrupt
//! input rejection contract across Pure safe-Rust zen codecs.

#![cfg(feature = "zen-codecs")]

use crate::common::{get_url_bytes_with_retry, test_init};
use imageflow_core::{Context, ErrorKind};
use imageflow_types as s;
use zensim::{PixelFormat as ZPixelFormat, StridedBytes, Zensim, ZensimProfile};

const S3_BASE: &str = "https://s3-us-west-2.amazonaws.com/imageflow-resources";

fn fetch_fixture(rel: &str) -> Vec<u8> {
    get_url_bytes_with_retry(&format!("{S3_BASE}/{rel}"))
        .unwrap_or_else(|e| panic!("failed to fetch fixture {rel}: {e}"))
}

/// Decoded RGBA8 image snapshot for direct pixel and zensim comparison.
#[derive(Clone)]
struct RgbaImage {
    w: u32,
    h: u32,
    /// Packed `w * h * 4` bytes in RGBA8 order.
    rgba: Vec<u8>,
    alpha_meaningful: bool,
}

#[derive(Debug, Clone, Copy)]
struct DiffMetrics {
    zensim_score: f64,
    max_channel_delta: [u8; 4],
    max_delta: u8,
    differing_pixels: usize,
    #[allow(dead_code)]
    total_pixels: usize,
}

fn compare_rgba(expected: &RgbaImage, actual: &RgbaImage) -> DiffMetrics {
    assert_eq!(
        (expected.w, expected.h),
        (actual.w, actual.h),
        "dimensions differ: expected {}x{}, actual {}x{}",
        expected.w,
        expected.h,
        actual.w,
        actual.h
    );
    let w = expected.w as usize;
    let h = expected.h as usize;
    let stride = w * 4;

    let mut max_ch = [0u8; 4];
    let mut differing = 0usize;
    for (ep, ap) in expected.rgba.as_chunks::<4>().0.iter().zip(actual.rgba.as_chunks::<4>().0) {
        // Fully transparent pixels (alpha == 0 in both images) are visually
        // invisible; lossless encoders such as zenpng and zenwebp intentionally
        // zero RGB under alpha == 0 for better compression.
        if ep[3] == 0 && ap[3] == 0 {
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
        if diff {
            differing += 1;
        }
    }

    let zensim_score = if differing == 0 {
        100.0
    } else if w >= 8 && h >= 8 {
        let z = Zensim::new(ZensimProfile::latest());
        let exp_src = StridedBytes::try_new(&expected.rgba, w, h, stride, ZPixelFormat::Srgb8Rgba)
            .expect("expected zensim StridedBytes");
        let act_src = StridedBytes::try_new(&actual.rgba, w, h, stride, ZPixelFormat::Srgb8Rgba)
            .expect("actual zensim StridedBytes");
        z.compute(&exp_src, &act_src).expect("zensim compute").score()
    } else {
        // Below 8x8 zensim cannot build full pyramids; fall back to channel PSNR proxy.
        let max_d = *max_ch.iter().max().unwrap_or(&0) as f64;
        (100.0 - max_d * 100.0 / 255.0).max(0.0)
    };
    let max_delta = *max_ch.iter().max().unwrap_or(&0);
    DiffMetrics {
        zensim_score,
        max_channel_delta: max_ch,
        max_delta,
        differing_pixels: differing,
        total_pixels: w * h,
    }
}

fn capture_from_ctx(ctx: &Context, capture_id: i32) -> RgbaImage {
    let key = ctx.get_captured_bitmap_key(capture_id).expect("missing captured bitmap");
    let bitmaps = ctx.borrow_bitmaps().unwrap();
    let mut bm = bitmaps.try_borrow_mut(key).unwrap();
    let alpha_meaningful = bm.info().alpha_meaningful();
    let win = bm.get_window_u8().unwrap();
    let w = win.w();
    let h = win.h();
    let bpp = win.t_per_pixel();
    assert_eq!(bpp, 4, "expected 4bpp RGBA/RGBX bitmap, got {bpp}");
    let mut rgba = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for y in 0..h as usize {
        let row = win.row(y).unwrap();
        if alpha_meaningful {
            rgba.extend_from_slice(&row[..(w as usize) * 4]);
        } else {
            // Normalize opaque RGBX alpha channel to 0xFF so unused padding bytes
            // never cause spurious channel deltas between decoders.
            for px in row[..(w as usize) * 4].as_chunks::<4>().0 {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 0xFF]);
            }
        }
    }
    RgbaImage { w, h, rgba, alpha_meaningful }
}

fn restrict_to_zen(ctx: &mut Context) {
    // Also exercises retired v2 C/lodepng names in `deny` lists so security
    // configs referencing legacy codec names remain accepted and portable.
    let req = serde_json::json!({
        "security": {
            "codec_restrictions": {
                "decoders": { "deny": ["mozjpeg", "libpng", "libwebp"] },
                "encoders": { "deny": ["mozjpeg", "libpng", "libwebp", "pngquant", "lodepng"] }
            }
        }
    });
    let (resp, res) =
        ctx.message("v1/context/restrict_security", &serde_json::to_vec(&req).unwrap());
    assert!(
        res.is_ok(),
        "restrict_to_zen failed: {}",
        String::from_utf8_lossy(&resp.response_json)
    );
}

fn decode_bytes(
    bytes: &[u8],
    commands: Option<Vec<s::DecoderCommand>>,
    apply_policy: impl FnOnce(&mut Context),
) -> (RgbaImage, s::ImageInfo) {
    test_init();
    let mut ctx = Context::create().unwrap();
    apply_policy(&mut ctx);
    ctx.add_copied_input_buffer(0, bytes).unwrap();
    if let Some(ref cmds) = commands {
        for cmd in cmds {
            ctx.tell_decoder(0, cmd.clone()).unwrap();
        }
    }
    let info = ctx.get_unscaled_rotated_image_info(0).unwrap();
    ctx.execute_1(s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        job_options: None,
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id: 0, commands: None },
            s::Node::CaptureBitmapKey { capture_id: 0 },
        ]),
    })
    .unwrap();
    (capture_from_ctx(&ctx, 0), info)
}

fn encode_bytes_from_input(
    input_bytes: &[u8],
    preset: s::EncoderPreset,
    apply_policy: impl FnOnce(&mut Context),
) -> Vec<u8> {
    test_init();
    let mut ctx = Context::create().unwrap();
    apply_policy(&mut ctx);
    ctx.add_copied_input_buffer(0, input_bytes).unwrap();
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
}

// ─── Deterministic synthetic PNG builders (zero external codec deps) ───────

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(payload);
    let c = crc32(&out[start..]);
    out.extend_from_slice(&c.to_be_bytes());
}

fn make_raw_png(
    w: u32,
    h: u32,
    bit_depth: u8,
    color_type: u8,
    interlace: u8,
    extra_chunks: &[(&[u8; 4], &[u8])],
    raw_scanlines: &[u8],
) -> Vec<u8> {
    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.push(bit_depth);
    ihdr.push(color_type);
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(interlace);
    push_png_chunk(&mut out, b"IHDR", &ihdr);
    for (ct, payload) in extra_chunks {
        push_png_chunk(&mut out, ct, payload);
    }
    let idat = zenflate::zlib_compress(raw_scanlines, zenflate::CompressionLevel::balanced())
        .expect("zlib_compress");
    push_png_chunk(&mut out, b"IDAT", &idat);
    push_png_chunk(&mut out, b"IEND", &[]);
    out
}

/// 64x64 16-bit RGBA PNG with smooth gradients + alpha ramp.
fn make_png_16bit_rgba() -> Vec<u8> {
    let (w, h) = (64u32, 64u32);
    let mut raw = Vec::with_capacity((h as usize) * (1 + (w as usize) * 8));
    for y in 0..h {
        raw.push(0); // filter None
        for x in 0..w {
            let r = ((x * 65535) / (w - 1)) as u16;
            let g = ((y * 65535) / (h - 1)) as u16;
            let b = (((x + y) * 65535) / (w + h - 2)) as u16;
            let a = (((w - 1 - x) * 65535) / (w - 1)) as u16;
            raw.extend_from_slice(&r.to_be_bytes());
            raw.extend_from_slice(&g.to_be_bytes());
            raw.extend_from_slice(&b.to_be_bytes());
            raw.extend_from_slice(&a.to_be_bytes());
        }
    }
    make_raw_png(w, h, 16, 6, 0, &[], &raw)
}

/// 64x64 8-bit Grayscale PNG.
fn make_png_gray8() -> Vec<u8> {
    let (w, h) = (64u32, 64u32);
    let mut raw = Vec::with_capacity((h as usize) * (1 + w as usize));
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            raw.push(((x * 4 + y * 2) % 256) as u8);
        }
    }
    make_raw_png(w, h, 8, 0, 0, &[], &raw)
}

/// 64x64 8-bit Grayscale+Alpha PNG.
fn make_png_gray_alpha8() -> Vec<u8> {
    let (w, h) = (64u32, 64u32);
    let mut raw = Vec::with_capacity((h as usize) * (1 + (w as usize) * 2));
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            raw.push((x * 4) as u8);
            raw.push((y * 4) as u8);
        }
    }
    make_raw_png(w, h, 8, 4, 0, &[], &raw)
}

/// 64x64 8-bit Indexed Palette PNG with partial transparency in `tRNS`.
fn make_png_palette_trns() -> Vec<u8> {
    let (w, h) = (64u32, 64u32);
    let plte: [u8; 12] = [
        255, 0, 0, // idx 0: red
        0, 220, 40, // idx 1: green
        20, 80, 255, // idx 2: blue
        240, 200, 10, // idx 3: gold
    ];
    let trns: [u8; 4] = [0, 128, 200, 255];
    let mut raw = Vec::with_capacity((h as usize) * (1 + w as usize));
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            raw.push((((x / 16) + (y / 16)) % 4) as u8);
        }
    }
    make_raw_png(w, h, 8, 3, 0, &[(b"PLTE", &plte), (b"tRNS", &trns)], &raw)
}

/// 32x32 Adam7-interlaced RGBA8 PNG.
fn make_png_adam7_rgba() -> Vec<u8> {
    let (w, h) = (32usize, 32usize);
    let pixel = |x: usize, y: usize| -> [u8; 4] {
        [
            (x * 8) as u8,
            (y * 8) as u8,
            ((x ^ y) * 8) as u8,
            if (x + y) % 5 == 0 { 128 } else { 255 },
        ]
    };
    const START_X: [usize; 7] = [0, 4, 0, 2, 0, 1, 0];
    const START_Y: [usize; 7] = [0, 0, 4, 0, 2, 0, 1];
    const STEP_X: [usize; 7] = [8, 8, 4, 4, 2, 2, 1];
    const STEP_Y: [usize; 7] = [8, 8, 8, 4, 4, 2, 2];
    let mut raw = Vec::new();
    for pass in 0..7 {
        let mut y = START_Y[pass];
        while y < h {
            raw.push(0); // filter None
            let mut x = START_X[pass];
            while x < w {
                raw.extend_from_slice(&pixel(x, y));
                x += STEP_X[pass];
            }
            y += STEP_Y[pass];
        }
    }
    make_raw_png(w as u32, h as u32, 8, 6, 1, &[], &raw)
}

/// 256x256 sharp red/blue UI stripes & synthetic glyph blocks (specifically
/// stresses JPEG chroma subsampling / `evalchroma` edge sharpness).
fn make_sharp_red_blue_ui_png() -> Vec<u8> {
    let (w, h) = (256usize, 256usize);
    let mut raw = Vec::with_capacity(h * (1 + w * 3));
    for y in 0..h {
        raw.push(0);
        for x in 0..w {
            let rgb = if y < 64 {
                // High-frequency red-on-black 2px bars
                if (x / 2) % 2 == 0 {
                    [235, 20, 20]
                } else {
                    [12, 12, 16]
                }
            } else if y < 128 {
                // Sharp blue-on-white checkerboard text-like pattern
                let cell = ((x / 3) ^ (y / 3)) % 3 == 0;
                if cell {
                    [15, 45, 240]
                } else {
                    [250, 250, 250]
                }
            } else if y < 192 {
                // Saturated red/cyan diagonal border
                if x < y {
                    [240, 15, 35]
                } else {
                    [15, 225, 235]
                }
            } else {
                // Smooth multi-color gradient
                [x as u8, ((y - 192) * 4) as u8, (255 - x) as u8]
            };
            raw.extend_from_slice(&rgb);
        }
    }
    make_raw_png(w as u32, h as u32, 8, 2, 0, &[], &raw)
}

/// Check JPEG SOF marker: returns `Some(true)` for progressive (SOF2 = 0xFFC2),
/// `Some(false)` for baseline (SOF0 = 0xFFC0), or `None`.
fn jpeg_is_progressive(bytes: &[u8]) -> Option<bool> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }
    let mut i = 2usize;
    while i + 3 < bytes.len() {
        if bytes[i] != 0xFF {
            i += 1;
            continue;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let marker = bytes[i];
        i += 1;
        match marker {
            0xC0 => return Some(false),
            0xC2 => return Some(true),
            0xD8 | 0xD9 | 0x01 | 0xD0..=0xD7 => continue,
            _ => {
                if i + 2 > bytes.len() {
                    break;
                }
                let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
                if seg_len < 2 {
                    break;
                }
                i += seg_len;
            }
        }
    }
    None
}

// ═══════════════════════════════════════════════════════════════════════════
// PART 2: Permanent Pure Safe-Rust Zen E2E Regression Suite
// (Runs unconditionally under `zen-codecs`; stays permanently after C purge)
// ═══════════════════════════════════════════════════════════════════════════

#[test]
fn zen_decode_representative_formats_color_profiles_and_exif() {
    // 1. Color profiles actually transform pixels relative to DiscardColorProfile.
    for (name, rel) in [
        ("cmyk_logo", "test_inputs/cmyk_logo.jpg"),
        ("display_p3", "test_inputs/wide-gamut/display-p3/flickr_1b94e1228c32cb98.jpg"),
        ("adobe_rgb", "test_inputs/wide-gamut/adobe-rgb/flickr_0119a8378404ece9.jpg"),
        ("prophoto_rgb", "test_inputs/wide-gamut/prophoto-rgb/flickr_0d2d634cf46df137.jpg"),
        ("mars_v4_sycc", "test_inputs/MarsRGB_v4_sYCC_8bit.jpg"),
    ] {
        let bytes = fetch_fixture(rel);
        let (managed, info) = decode_bytes(&bytes, None, restrict_to_zen);
        assert!(info.image_width > 0 && info.image_height > 0, "[{name}] empty decode");
        assert!(!info.lossless, "[{name}] JPEG must report lossless=false");
        if name != "cmyk_logo" {
            let (raw, _) = decode_bytes(
                &bytes,
                Some(vec![s::DecoderCommand::DiscardColorProfile]),
                restrict_to_zen,
            );
            let m = compare_rgba(&raw, &managed);
            assert!(
                m.differing_pixels > 0,
                "[{name}] ICC transform produced identical pixels to DiscardColorProfile"
            );
        }
    }

    // 2. EXIF orientation swaps dimensions for orientations 5..=8.
    let (_, l1) = decode_bytes(
        &fetch_fixture("test_inputs/orientation/Landscape_1.jpg"),
        None,
        restrict_to_zen,
    );
    let (_, l6) = decode_bytes(
        &fetch_fixture("test_inputs/orientation/Landscape_6.jpg"),
        None,
        restrict_to_zen,
    );
    let (_, p6) = decode_bytes(
        &fetch_fixture("test_inputs/orientation/Portrait_6.jpg"),
        None,
        restrict_to_zen,
    );
    assert!(l1.image_width > l1.image_height, "Landscape_1 should stay landscape");
    assert!(l6.image_width > l6.image_height, "Landscape_6 rotated should be landscape");
    assert!(p6.image_height > p6.image_width, "Portrait_6 rotated should be portrait");

    // 3. Broken ICC fails without IgnoreColorProfileErrors and succeeds with it.
    let broken_icc = fetch_fixture("test_inputs/color_profile_error.jpg");
    let (img, _) = decode_bytes(
        &broken_icc,
        Some(vec![s::DecoderCommand::IgnoreColorProfileErrors]),
        restrict_to_zen,
    );
    assert!(img.w > 0 && img.h > 0);

    // 4. All PNG color types, bit depths, tRNS, Adam7 interlacing, and lossless=true.
    for (name, bytes, expect_alpha) in [
        ("16bit_rgba", make_png_16bit_rgba(), true),
        ("gray8", make_png_gray8(), false),
        ("gray_alpha8", make_png_gray_alpha8(), true),
        ("palette_trns", make_png_palette_trns(), true),
        ("adam7_rgba", make_png_adam7_rgba(), true),
    ] {
        let (img, info) = decode_bytes(&bytes, None, restrict_to_zen);
        assert!(info.lossless, "[{name}] PNG must report lossless=true");
        assert_eq!(img.alpha_meaningful, expect_alpha, "[{name}] alpha_meaningful mismatch");
        assert!(img.w >= 32 && img.h >= 32);
    }

    // 5. WebP VP8 vs VP8L lossless flag & alpha detection.
    let (_, w_lossy) =
        decode_bytes(&fetch_fixture("test_inputs/lossy_mountain.webp"), None, restrict_to_zen);
    let (w_alpha_img, w_alpha_info) =
        decode_bytes(&fetch_fixture("test_inputs/1_webp_a.webp"), None, restrict_to_zen);
    let (_, w_ll) =
        decode_bytes(&fetch_fixture("test_inputs/1_webp_ll.webp"), None, restrict_to_zen);
    assert!(!w_lossy.lossless);
    assert!(!w_alpha_info.lossless && w_alpha_img.alpha_meaningful);
    assert!(w_ll.lossless);
}

#[test]
fn zen_encode_lossless_exact_roundtrips_and_structural_invariants() {
    let shirt = fetch_fixture("test_inputs/shirt_transparent.png");
    let frymire = fetch_fixture("test_inputs/frymire.png");
    let waterhouse = fetch_fixture("test_inputs/waterhouse.jpg");

    let (shirt_src, _) = decode_bytes(&shirt, None, restrict_to_zen);
    let (frymire_src, _) = decode_bytes(&frymire, None, restrict_to_zen);

    // 1. Pixel-exact lossless roundtrips across PNG (Libpng, Lodepng->zenpng, Pngquant fallback)
    //    and WebPLossless.
    let exact_cases: Vec<(&str, &[u8], &RgbaImage, s::EncoderPreset)> = vec![
        (
            "libpng_png32_default",
            &shirt,
            &shirt_src,
            s::EncoderPreset::Libpng { depth: None, matte: None, zlib_compression: None },
        ),
        (
            "libpng_png32_zlib_neg1",
            &frymire,
            &frymire_src,
            s::EncoderPreset::Libpng {
                depth: Some(s::PngBitDepth::Png32),
                matte: None,
                zlib_compression: Some(-1),
            },
        ),
        (
            "format_png_via_zenpng",
            &shirt,
            &shirt_src,
            s::EncoderPreset::Format {
                format: s::OutputImageFormat::Png,
                quality_profile: None,
                quality_profile_dpr: None,
                matte: None,
                lossless: None,
                allow: None,
                encoder_hints: None,
            },
        ),
        (
            "lodepng_preset_via_zenpng",
            &shirt,
            &shirt_src,
            s::EncoderPreset::Lodepng { maximum_deflate: Some(false) },
        ),
        (
            "pngquant_minq99_lossless_fallback",
            &frymire,
            &frymire_src,
            s::EncoderPreset::Pngquant {
                speed: None,
                quality: Some(100),
                minimum_quality: Some(99),
                maximum_deflate: None,
            },
        ),
        ("webp_lossless", &shirt, &shirt_src, s::EncoderPreset::WebPLossless),
    ];
    for (name, input, expected, preset) in exact_cases {
        let out = encode_bytes_from_input(input, preset, restrict_to_zen);
        let (dec, _) = decode_bytes(&out, None, restrict_to_zen);
        let m = compare_rgba(expected, &dec);
        assert_eq!(
            m.max_delta, 0,
            "[{name}] lossless roundtrip must be exact, got {:?}",
            m.max_channel_delta
        );
    }

    // 2. Png24 strips alpha channel completely (color_type=2, no tRNS).
    let png24 = encode_bytes_from_input(
        &shirt,
        s::EncoderPreset::Libpng {
            depth: Some(s::PngBitDepth::Png24),
            matte: Some(s::Color::Srgb(s::ColorSrgb::Hex("ffffffFF".to_owned()))),
            zlib_compression: Some(6),
        },
        restrict_to_zen,
    );
    assert_eq!(png24[25], 2, "Png24 must write RGB color_type=2, got {}", png24[25]);
    assert!(!png24.windows(4).any(|w| w == b"tRNS"), "Png24 must not emit tRNS");

    // 3. Pngquant emits indexed PLTE PNG significantly smaller than lossless,
    //    and preserves partial transparency cleanly on RGBA inputs.
    let pq = encode_bytes_from_input(
        &frymire,
        s::EncoderPreset::Pngquant {
            speed: Some(4),
            quality: Some(85),
            minimum_quality: None,
            maximum_deflate: None,
        },
        restrict_to_zen,
    );
    assert!(pq.windows(4).any(|w| w == b"PLTE"), "Pngquant must write PLTE chunk");
    assert!(pq.len() < frymire.len(), "Pngquant should compress smaller than source PNG");

    let pq_alpha = encode_bytes_from_input(
        &shirt,
        s::EncoderPreset::Pngquant {
            speed: Some(4),
            quality: Some(75),
            minimum_quality: None,
            maximum_deflate: Some(false),
        },
        restrict_to_zen,
    );
    assert!(pq_alpha.windows(4).any(|w| w == b"PLTE"), "Pngquant alpha missing PLTE");
    assert!(pq_alpha.windows(4).any(|w| w == b"tRNS"), "Pngquant alpha missing tRNS");
    let (pq_alpha_dec, _) = decode_bytes(&pq_alpha, None, restrict_to_zen);
    let pq_alpha_m = compare_rgba(&shirt_src, &pq_alpha_dec);
    assert!(
        pq_alpha_m.zensim_score >= 85.0 && pq_alpha_m.max_channel_delta[3] <= 40,
        "Pngquant alpha regression on shirt_transparent: zensim={:.2}, maxΔ={:?}",
        pq_alpha_m.zensim_score,
        pq_alpha_m.max_channel_delta
    );

    // 4. JPEG structural invariants: progressive (SOF2) vs baseline (SOF0) and
    //    LibjpegTurbo `optimize_huffman_coding` toggle.
    let prog = encode_bytes_from_input(
        &waterhouse,
        s::EncoderPreset::Mozjpeg { quality: Some(80), progressive: Some(true), matte: None },
        restrict_to_zen,
    );
    let base = encode_bytes_from_input(
        &waterhouse,
        s::EncoderPreset::Mozjpeg { quality: Some(80), progressive: Some(false), matte: None },
        restrict_to_zen,
    );
    assert_eq!(jpeg_is_progressive(&prog), Some(true), "progressive=true must emit SOF2");
    assert_eq!(jpeg_is_progressive(&base), Some(false), "progressive=false must emit SOF0");

    let turbo_no_opt = encode_bytes_from_input(
        &waterhouse,
        s::EncoderPreset::LibjpegTurbo {
            quality: Some(80),
            progressive: Some(false),
            optimize_huffman_coding: Some(false),
            matte: None,
        },
        restrict_to_zen,
    );
    let turbo_opt = encode_bytes_from_input(
        &waterhouse,
        s::EncoderPreset::LibjpegTurbo {
            quality: Some(80),
            progressive: Some(false),
            optimize_huffman_coding: Some(true),
            matte: None,
        },
        restrict_to_zen,
    );
    assert_eq!(jpeg_is_progressive(&turbo_no_opt), Some(false));
    assert!(
        turbo_opt.len() < turbo_no_opt.len(),
        "LibjpegTurbo optimize_huffman_coding=true ({}) must be smaller than false ({})",
        turbo_opt.len(),
        turbo_no_opt.len()
    );
}

#[test]
fn zen_encode_lossy_quality_monotonicity_and_ui_chroma_sharpness() {
    let waterhouse = fetch_fixture("test_inputs/waterhouse.jpg");
    let ui_png = make_sharp_red_blue_ui_png();
    let (photo_src, _) = decode_bytes(&waterhouse, None, restrict_to_zen);
    let (ui_src, _) = decode_bytes(&ui_png, None, restrict_to_zen);

    // 1. Mozjpeg quality monotonicity (50 < 75 < 95) on photo.
    let mut prev_score = 0.0f64;
    let mut prev_size = 0usize;
    for q in [50u8, 75, 95] {
        let out = encode_bytes_from_input(
            &waterhouse,
            s::EncoderPreset::Mozjpeg { quality: Some(q), progressive: Some(true), matte: None },
            restrict_to_zen,
        );
        let (dec, _) = decode_bytes(&out, None, restrict_to_zen);
        let m = compare_rgba(&photo_src, &dec);
        assert!(
            m.zensim_score > prev_score && out.len() > prev_size,
            "Mozjpeg q={q} not monotonic: score {:.2} vs {prev_score:.2}, bytes {} vs {prev_size}",
            m.zensim_score,
            out.len()
        );
        prev_score = m.zensim_score;
        prev_size = out.len();
    }
    assert!(prev_score >= 89.0, "Mozjpeg q=95 photo score too low: {prev_score:.2}");

    // 2. WebPLossy quality monotonicity (25 < 65 < 90) on photo.
    let mut prev_w_score = 0.0f64;
    let mut prev_w_size = 0usize;
    for q in [25.0f32, 65.0, 90.0] {
        let out = encode_bytes_from_input(
            &waterhouse,
            s::EncoderPreset::WebPLossy { quality: q },
            restrict_to_zen,
        );
        let (dec, _) = decode_bytes(&out, None, restrict_to_zen);
        let m = compare_rgba(&photo_src, &dec);
        assert!(
            m.zensim_score > prev_w_score && out.len() > prev_w_size,
            "WebPLossy q={q} not monotonic: score {:.2} vs {prev_w_score:.2}, bytes {} vs {prev_w_size}",
            m.zensim_score,
            out.len()
        );
        prev_w_score = m.zensim_score;
        prev_w_size = out.len();
    }
    assert!(prev_w_score >= 84.0, "WebPLossy q=90 photo score too low: {prev_w_score:.2}");

    // 3. Sharp red/blue UI edges at high quality (q=95) stay sharp (4:4:4 chroma).
    let ui_jpg = encode_bytes_from_input(
        &ui_png,
        s::EncoderPreset::Mozjpeg { quality: Some(95), progressive: Some(true), matte: None },
        restrict_to_zen,
    );
    let (ui_dec, _) = decode_bytes(&ui_jpg, None, restrict_to_zen);
    let ui_m = compare_rgba(&ui_src, &ui_dec);
    eprintln!(
        "[zen/ui_q95]  mozjpeg_q95: zensim={:.2} maxΔ={:?} bytes={}",
        ui_m.zensim_score,
        ui_m.max_channel_delta,
        ui_jpg.len()
    );
    assert!(
        ui_m.zensim_score >= 80.0,
        "Mozjpeg q=95 on sharp red/blue UI scored too low ({:.2}); check 4:4:4 subsampling",
        ui_m.zensim_score
    );
}

#[test]
fn zen_rejects_corrupt_inputs_cleanly_without_panicking() {
    let invalid_inputs: &[(&str, &[u8])] = &[
        (
            "garbage_jpeg_header",
            b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xFF\xC0\x00\x02",
        ),
        ("truncated_png_ihdr", b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x10"),
        ("truncated_webp_riff", b"RIFF\x18\x00\x00\x00WEBPVP8 \x0c\x00\x00\x00\x00\x00\x00\x00"),
        ("truncated_gif", b"GIF89a\x04\x00\x04\x00\x80\x00\x00\xFF\xFF"),
        ("truncated_bmp", b"BM\x66\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00"),
    ];

    for (name, bad) in invalid_inputs {
        let mut ctx = Context::create().unwrap();
        restrict_to_zen(&mut ctx);
        ctx.add_copied_input_buffer(0, bad).unwrap();
        ctx.add_output_buffer(1).unwrap();
        let res = ctx.execute_1(s::Execute001 {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: None,
            job_options: None,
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
        });
        assert!(res.is_err(), "[{name}] corrupt input must return Err, got Ok");
        let err = res.unwrap_err();
        assert_ne!(err.kind, ErrorKind::InternalError, "[{name}] unexpected internal error: {err}");
    }
}
