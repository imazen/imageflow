use super::evalchroma::evalchroma_matted_subsampling;
use super::streaming::{
    build_encode_row_plan, opaque_matte_to_zenpixels_color, prepare_encoder_pixels,
};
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
            preset: s::EncoderPreset::Libpng { depth: None, matte: None, zlib_compression: None },
        },
    );
    let req = s::Build001 {
        builder_config: None,
        io: vec![
            s::IoObject { io_id: 1, direction: s::IoDirection::Out, io: s::IoEnum::OutputBuffer },
            s::IoObject { io_id: 2, direction: s::IoDirection::Out, io: s::IoEnum::OutputBuffer },
            s::IoObject { io_id: 3, direction: s::IoDirection::Out, io: s::IoEnum::OutputBuffer },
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
            zenpixels::PixelView::new(&f0, 16, 16, 64, zenpixels::PixelFormat::RGBA8_SRGB).unwrap();
        let pv1 =
            zenpixels::PixelView::new(&f1, 16, 16, 64, zenpixels::PixelFormat::RGBA8_SRGB).unwrap();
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
            s::IoObject { io_id: 1, direction: s::IoDirection::Out, io: s::IoEnum::OutputBuffer },
            s::IoObject { io_id: 2, direction: s::IoDirection::Out, io: s::IoEnum::OutputBuffer },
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
                            matte: Some(s::Color::Srgb(s::ColorSrgb::Hex("ff000080".to_owned()))),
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
                            matte: Some(s::Color::Srgb(s::ColorSrgb::Hex("00ff00ff".to_owned()))),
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
    probe_ctx.enabled_codecs.decoders.retain(|d| *d == crate::codecs::NamedDecoders::ZenPngDecoder);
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
        ctx.enabled_codecs.encoders.retain(|e| *e == crate::codecs::NamedEncoders::ZenJpegEncoder);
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

    let ok_bytes = run_with_budget(24_000).expect("24000 B budget fits 22528 B streaming strip");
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
    let (cow, st, fmt) =
        prepare_encoder_pixels(&src, 4, 2, stride, false, None, false, true, false, false, true)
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
    crate::graphics::bitmaps::apply_matte_rgba_bytes(&mut expected, white).unwrap();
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
        [
            linear_srgb::iec::srgb_to_linear(240.0 / 255.0),
            linear_srgb::iec::srgb_to_linear(220.0 / 255.0),
            linear_srgb::iec::srgb_to_linear(180.0 / 255.0),
        ],
        zenpixels::Primaries::Bt709,
    );
    let plan = build_encode_row_plan(
        zenpixels::PixelFormat::RGBA8_SRGB,
        true,
        Some(matte),
        zenpixels::PixelFormat::RGB8_SRGB,
    )
    .unwrap();
    let max_s = ::evalchroma::PixelSize { cb: (2, 2), cr: (2, 2) };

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
            let expected = ::evalchroma::adjust_sampling(img_ref, max_s, q).subsampling;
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
            s::IoObject { io_id: 1, direction: s::IoDirection::Out, io: s::IoEnum::OutputBuffer },
            s::IoObject { io_id: 2, direction: s::IoDirection::Out, io: s::IoEnum::OutputBuffer },
            s::IoObject { io_id: 3, direction: s::IoDirection::Out, io: s::IoEnum::OutputBuffer },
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

#[test]
fn compaction_prescan_gray_and_opaque_roundtrip_bit_exact() {
    // 1. Verify all 256 gray levels 0..=255 round-trip bit-identically through RowPlan:
    //    RGBX8 -> GRAY8, RGBA8(opaque) -> GRAY8, RGBA8 -> GRAYA8, and RGBA8 + gray matte -> GRAY8.
    let mut rgbx_row = Vec::with_capacity(256 * 4);
    let mut rgba_opaque_row = Vec::with_capacity(256 * 4);
    let mut rgba_alpha_row = Vec::with_capacity(256 * 4);
    for v in 0u8..=255 {
        rgbx_row.extend_from_slice(&[v, v, v, 0]);
        rgba_opaque_row.extend_from_slice(&[v, v, v, 255]);
        rgba_alpha_row.extend_from_slice(&[v, v, v, v.wrapping_mul(37)]);
    }

    let plan_rgbx_gray = build_encode_row_plan(
        zenpixels::PixelFormat::RGBX8_SRGB,
        false,
        None,
        zenpixels::PixelFormat::GRAY8_SRGB,
    )
    .unwrap();
    let mut out_gray = vec![0u8; 256];
    plan_rgbx_gray.convert_row(&rgbx_row, &mut out_gray, 256).unwrap();
    for v in 0u8..=255 {
        assert_eq!(out_gray[v as usize], v, "RGBX8->GRAY8 mismatch at {v}");
    }

    plan_rgbx_gray.convert_row(&rgba_opaque_row, &mut out_gray, 256).unwrap();
    for v in 0u8..=255 {
        assert_eq!(out_gray[v as usize], v, "RGBA8(opaque)->GRAY8 mismatch at {v}");
    }

    let plan_rgba_graya = build_encode_row_plan(
        zenpixels::PixelFormat::RGBA8_SRGB,
        false,
        None,
        zenpixels::PixelFormat::GRAYA8_SRGB,
    )
    .unwrap();
    let mut out_graya = vec![0u8; 256 * 2];
    plan_rgba_graya.convert_row(&rgba_alpha_row, &mut out_graya, 256).unwrap();
    for v in 0u8..=255 {
        assert_eq!(out_graya[v as usize * 2], v, "RGBA8->GRAYA8 gray mismatch at {v}");
        assert_eq!(
            out_graya[v as usize * 2 + 1],
            v.wrapping_mul(37),
            "RGBA8->GRAYA8 alpha mismatch at {v}"
        );
    }

    for matte_hex in ["FFFFFFFF", "000000FF", "808080FF"] {
        let matte_col = s::Color::Srgb(s::ColorSrgb::Hex(matte_hex.to_owned()));
        let (zpc_matte, is_gray) = opaque_matte_to_zenpixels_color(&matte_col).unwrap().unwrap();
        assert!(is_gray);
        let plan_gray = build_encode_row_plan(
            zenpixels::PixelFormat::RGBA8_SRGB,
            true,
            Some(zpc_matte),
            zenpixels::PixelFormat::GRAY8_SRGB,
        )
        .unwrap();
        let plan_rgb = build_encode_row_plan(
            zenpixels::PixelFormat::RGBA8_SRGB,
            true,
            Some(zpc_matte),
            zenpixels::PixelFormat::RGB8_SRGB,
        )
        .unwrap();
        let mut out_g = vec![0u8; 256];
        let mut out_rgb = vec![0u8; 256 * 3];
        plan_gray.convert_row(&rgba_alpha_row, &mut out_g, 256).unwrap();
        plan_rgb.convert_row(&rgba_alpha_row, &mut out_rgb, 256).unwrap();
        for v in 0u8..=255 {
            let r = out_rgb[v as usize * 3];
            let g = out_rgb[v as usize * 3 + 1];
            let b = out_rgb[v as usize * 3 + 2];
            assert_eq!((r, g, b), (r, r, r), "gray matte {matte_hex} must stay neutral");
            assert_eq!(out_g[v as usize], r, "RGBA8+{matte_hex}->GRAY8 must match RGB8 R at {v}");
        }
    }

    // 2. End-to-end PNG IHDR color_type checks under streaming (`zlib_compression: 0`
    //    and default `Fast` with `MemBudgetPolicy` forcing `prefer_streaming(true)`).
    let encode_png = |fmt: s::PixelFormat,
                      hex: &str,
                      depth: Option<s::PngBitDepth>,
                      zlib: Option<i32>,
                      force_stream: bool|
     -> Vec<u8> {
        let mut ctx = Context::create().unwrap();
        if force_stream {
            let mut policy = s::MemBudgetPolicy::default();
            policy.require_est_bytes_below = Some(64 * 1024 * 1024);
            ctx.security.mem_budget_policy = Some(Box::new(policy));
        }
        ctx.add_output_buffer(1).unwrap();
        ctx.execute_1(s::Execute001 {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: None,
            job_options: None,
            framewise: s::Framewise::Steps(vec![
                s::Node::CreateCanvas {
                    w: 32,
                    h: 32,
                    format: fmt,
                    color: s::Color::Srgb(s::ColorSrgb::Hex(hex.to_owned())),
                },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Libpng { depth, matte: None, zlib_compression: zlib },
                },
            ]),
        })
        .unwrap();
        ctx.take_output_buffer(1).unwrap()
    };

    for (zlib, force_stream) in [(Some(0), false), (None, true)] {
        // Opaque gray -> PNG color_type 0 (Grayscale)
        let p_gray = encode_png(s::PixelFormat::Bgr32, "7A7A7AFF", None, zlib, force_stream);
        assert_eq!(p_gray[25], 0, "opaque gray PNG (z={zlib:?}) expected color_type=0");
        assert_eq!(decode_first_pixel_rgba(&p_gray), (0x7A, 0x7A, 0x7A, 255));

        // Transparent gray -> PNG color_type 4 (GrayscaleAlpha)
        let p_graya = encode_png(s::PixelFormat::Bgra32, "7A7A7A80", None, zlib, force_stream);
        assert_eq!(p_graya[25], 4, "transparent gray PNG (z={zlib:?}) expected color_type=4");
        assert_eq!(decode_first_pixel_rgba(&p_graya), (0x7A, 0x7A, 0x7A, 0x80));

        // All-opaque Bgra32 color -> drops dead alpha -> PNG color_type 2 (RGB)
        let p_rgb = encode_png(s::PixelFormat::Bgra32, "336699FF", None, zlib, force_stream);
        assert_eq!(p_rgb[25], 2, "opaque Bgra32 color PNG (z={zlib:?}) expected color_type=2");
        assert_eq!(decode_first_pixel_rgba(&p_rgb), (0x33, 0x66, 0x99, 255));

        // Explicit Png24 on gray keeps color_type=2 (RGB)
        let p_24 = encode_png(
            s::PixelFormat::Bgr32,
            "7A7A7AFF",
            Some(s::PngBitDepth::Png24),
            zlib,
            force_stream,
        );
        assert_eq!(p_24[25], 2, "explicit Png24 must keep color_type=2");

        // Explicit Png32 on opaque gray keeps color_type=6 (RGBA)
        let p_32 = encode_png(
            s::PixelFormat::Bgr32,
            "7A7A7AFF",
            Some(s::PngBitDepth::Png32),
            zlib,
            force_stream,
        );
        assert_eq!(p_32[25], 6, "explicit Png32 must keep color_type=6");
    }
}

#[test]
fn streaming_png_writes_directly_to_file_io_and_matches_memory_buffer() {
    let home = std::env::var_os("HOME").expect("HOME set");
    let tmp_dir = std::path::PathBuf::from(home).join("tmp");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let pid = std::process::id();

    for (tag, zlib) in [("z0", Some(0)), ("fast", None)] {
        let out_path = tmp_dir.join(format!("test_stream_png_{tag}_{pid}.png"));
        let _ = std::fs::remove_file(&out_path);

        let run = |to_file: bool| -> Vec<u8> {
            let mut ctx = Context::create().unwrap();
            ctx.set_allow_io_filename(true);
            let mut policy = s::MemBudgetPolicy::default();
            policy.require_est_bytes_below = Some(64 * 1024 * 1024);
            ctx.security.mem_budget_policy = Some(Box::new(policy));
            let io_obj = if to_file {
                s::IoObject {
                    io_id: 1,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::Filename(out_path.to_string_lossy().into_owned()),
                }
            } else {
                s::IoObject {
                    io_id: 1,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                }
            };
            let req = s::Build001 {
                builder_config: None,
                io: vec![io_obj],
                framewise: s::Framewise::Steps(vec![
                    s::Node::CreateCanvas {
                        w: 96,
                        h: 80,
                        format: s::PixelFormat::Bgra32,
                        color: s::Color::Srgb(s::ColorSrgb::Hex("33669980".to_owned())),
                    },
                    s::Node::Encode {
                        io_id: 1,
                        preset: s::EncoderPreset::Libpng {
                            depth: Some(s::PngBitDepth::Png24),
                            matte: Some(s::Color::Srgb(s::ColorSrgb::Hex("FFFFFFFF".to_owned()))),
                            zlib_compression: zlib,
                        },
                    },
                ]),
            };
            let (resp, res) = ctx.message("v1/build", &serde_json::to_vec(&req).unwrap());
            assert!(res.is_ok() && resp.status_code == 200, "{tag}: {:?}", resp);
            if to_file {
                drop(ctx);
                let bytes = std::fs::read(&out_path).unwrap();
                let _ = std::fs::remove_file(&out_path);
                bytes
            } else {
                ctx.take_output_buffer(1).unwrap()
            }
        };

        let mem_bytes = run(false);
        let file_bytes = run(true);
        assert_eq!(
            file_bytes, mem_bytes,
            "{tag}: direct WriteFile streaming PNG must match WriteVec byte-for-byte"
        );
        let px = decode_first_pixel_rgba(&file_bytes);
        assert!(px.0 > 180 && px.1 > 190 && px.2 > 200 && px.3 == 255, "{tag}: {px:?}");
    }
}

#[test]
fn opaque_bgra32_skips_matte_via_compaction_prescan() {
    let magenta = s::Color::Srgb(s::ColorSrgb::Hex("FF00FFFF".to_owned()));
    let presets = [
        (
            "native_jpeg",
            s::EncoderPreset::LibjpegTurbo {
                quality: Some(85),
                progressive: Some(false),
                optimize_huffman_coding: Some(true),
                matte: Some(magenta.clone()),
            },
        ),
        (
            "mozjpeg_rs",
            s::EncoderPreset::Mozjpeg {
                quality: Some(85),
                progressive: Some(false),
                matte: Some(magenta),
            },
        ),
    ];
    for (label, preset) in presets {
        let run = |fmt: s::PixelFormat| -> Vec<u8> {
            let mut ctx = Context::create().unwrap();
            ctx.add_output_buffer(1).unwrap();
            ctx.execute_1(s::Execute001 {
                graph_recording: Some(s::Build001GraphRecording::off()),
                security: None,
                job_options: None,
                framewise: s::Framewise::Steps(vec![
                    s::Node::CreateCanvas {
                        w: 48,
                        h: 32,
                        format: fmt,
                        color: s::Color::Srgb(s::ColorSrgb::Hex("224466FF".to_owned())),
                    },
                    s::Node::Encode { io_id: 1, preset: preset.clone() },
                ]),
            })
            .unwrap();
            ctx.take_output_buffer(1).unwrap()
        };
        let bgra_bytes = run(s::PixelFormat::Bgra32);
        let bgr_bytes = run(s::PixelFormat::Bgr32);
        assert_eq!(
            bgra_bytes, bgr_bytes,
            "{label}: all-opaque Bgra32 must skip matte and match Bgr32 byte-for-byte"
        );
    }
}

#[test]
#[ignore = "manual 12 MP wall-time microbenchmark (run with --release --ignored --nocapture)"]
fn bench_12mp_uncompressed_png_vs_bmp() {
    use crate::graphics::bitmaps::{Bitmap, BitmapCompositing, PixelLayout};
    use std::time::Instant;

    let (w, h) = (4000u32, 3000u32);
    let home = std::env::var_os("HOME").expect("HOME set");
    let tmp_dir = std::path::PathBuf::from(home).join("tmp");
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let pid = std::process::id();

    let make_ctx_and_bitmap = |alpha_meaningful: bool, px: [u8; 4]| {
        let ctx = Context::create().unwrap();
        let mut bmp = Bitmap::create_u8(
            w,
            h,
            PixelLayout::RGBA,
            alpha_meaningful,
            BitmapCompositing::ReplaceSelf,
        )
        .unwrap();
        {
            let (bytes, stride) = bmp.as_strided_mut();
            for y in 0..h as usize {
                let row = &mut bytes[y * stride..y * stride + (w as usize) * 4];
                for dst in row.as_chunks_mut::<4>().0 {
                    *dst = px;
                }
            }
        }
        let key = ctx.borrow_bitmaps_mut().unwrap().insert_bitmap(bmp);
        (ctx, key)
    };

    fn time_case(label: &str, mut f: impl FnMut() -> usize) {
        let _ = f(); // warmup
        let mut times_ms = Vec::with_capacity(5);
        let mut out_len = 0usize;
        for _ in 0..5 {
            let t0 = Instant::now();
            out_len = f();
            times_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
        }
        times_ms.sort_by(|a, b| a.total_cmp(b));
        eprintln!(
            "{label:<46} min={:6.2}ms  med={:6.2}ms  size={:>10} B",
            times_ms[0], times_ms[2], out_len
        );
    }

    let preset_dummy =
        s::EncoderPreset::Libpng { depth: None, matte: None, zlib_compression: None };
    let white = s::Color::Srgb(s::ColorSrgb::Hex("FFFFFFFF".to_owned()));

    // 1. Opaque color 12 MP: BMP vs uncompressed PNG24 (mem & file) vs Fast PNG (file)
    let (ctx_col, key_col) = make_ctx_and_bitmap(false, [0x33, 0x66, 0x99, 0xFF]);
    let file_bmp = tmp_dir.join(format!("bench_12mp_{pid}.bmp"));
    let file_png = tmp_dir.join(format!("bench_12mp_{pid}.png"));

    time_case("opaque_color_12mp_bmp_mem", || {
        let io = IoProxy::create_output_buffer(&ctx_col, 1).unwrap();
        let mut enc = ZenEncoder::create_bmp(&ctx_col, io, None).unwrap();
        enc.write_frame(&ctx_col, &preset_dummy, key_col, &[]).unwrap();
        let io = Box::new(enc).into_io().unwrap();
        io.into_output_vec().unwrap().len()
    });
    time_case("opaque_color_12mp_bmp_file", || {
        let io = IoProxy::write_file(&ctx_col, file_bmp.clone(), 1).unwrap();
        let mut enc = ZenEncoder::create_bmp(&ctx_col, io, None).unwrap();
        enc.write_frame(&ctx_col, &preset_dummy, key_col, &[]).unwrap();
        let _ = Box::new(enc).into_io().unwrap();
        std::fs::metadata(&file_bmp).unwrap().len() as usize
    });
    time_case("opaque_color_12mp_png24_z0_mem", || {
        let io = IoProxy::create_output_buffer(&ctx_col, 1).unwrap();
        let mut enc = ZenEncoder::create_png_with_options(
            &ctx_col,
            io,
            Some(s::PngBitDepth::Png24),
            Some(0),
            None,
            None,
        )
        .unwrap();
        enc.write_frame(&ctx_col, &preset_dummy, key_col, &[]).unwrap();
        let io = Box::new(enc).into_io().unwrap();
        io.into_output_vec().unwrap().len()
    });
    time_case("opaque_color_12mp_png24_z0_file", || {
        let io = IoProxy::write_file(&ctx_col, file_png.clone(), 1).unwrap();
        let mut enc = ZenEncoder::create_png_with_options(
            &ctx_col,
            io,
            Some(s::PngBitDepth::Png24),
            Some(0),
            None,
            None,
        )
        .unwrap();
        enc.write_frame(&ctx_col, &preset_dummy, key_col, &[]).unwrap();
        let _ = Box::new(enc).into_io().unwrap();
        std::fs::metadata(&file_png).unwrap().len() as usize
    });
    time_case("opaque_color_12mp_png_fast_stream_file", || {
        let io = IoProxy::write_file(&ctx_col, file_png.clone(), 1).unwrap();
        let mut enc =
            ZenEncoder::create_png_with_options(&ctx_col, io, None, None, None, None).unwrap();
        enc.write_frame(&ctx_col, &preset_dummy, key_col, &[]).unwrap();
        let _ = Box::new(enc).into_io().unwrap();
        std::fs::metadata(&file_png).unwrap().len() as usize
    });
    drop(ctx_col);

    // 2. Opaque gray 12 MP: uncompressed GRAY8 PNG (auto via CompactionReport)
    let (ctx_gray, key_gray) = make_ctx_and_bitmap(false, [0x80, 0x80, 0x80, 0xFF]);
    time_case("opaque_gray_12mp_png_auto_z0_file", || {
        let io = IoProxy::write_file(&ctx_gray, file_png.clone(), 1).unwrap();
        let mut enc =
            ZenEncoder::create_png_with_options(&ctx_gray, io, None, Some(0), None, None).unwrap();
        enc.write_frame(&ctx_gray, &preset_dummy, key_gray, &[]).unwrap();
        let _ = Box::new(enc).into_io().unwrap();
        std::fs::metadata(&file_png).unwrap().len() as usize
    });
    drop(ctx_gray);

    // 3. Transparent 12 MP + white matte: z0 PNG, Fast PNG, zenjpeg q85
    let (ctx_alpha, key_alpha) = make_ctx_and_bitmap(true, [0x33, 0x66, 0x99, 0x80]);
    time_case("alpha_matte_12mp_png24_z0_file", || {
        let io = IoProxy::write_file(&ctx_alpha, file_png.clone(), 1).unwrap();
        let mut enc = ZenEncoder::create_png_with_options(
            &ctx_alpha,
            io,
            Some(s::PngBitDepth::Png24),
            Some(0),
            None,
            Some(white.clone()),
        )
        .unwrap();
        enc.write_frame(&ctx_alpha, &preset_dummy, key_alpha, &[]).unwrap();
        let _ = Box::new(enc).into_io().unwrap();
        std::fs::metadata(&file_png).unwrap().len() as usize
    });
    time_case("alpha_matte_12mp_png24_fast_stream_file", || {
        let io = IoProxy::write_file(&ctx_alpha, file_png.clone(), 1).unwrap();
        let mut enc = ZenEncoder::create_png_with_options(
            &ctx_alpha,
            io,
            Some(s::PngBitDepth::Png24),
            None,
            None,
            Some(white.clone()),
        )
        .unwrap();
        enc.write_frame(&ctx_alpha, &preset_dummy, key_alpha, &[]).unwrap();
        let _ = Box::new(enc).into_io().unwrap();
        std::fs::metadata(&file_png).unwrap().len() as usize
    });
    time_case("alpha_matte_12mp_zenjpeg_q85_file", || {
        let io = IoProxy::write_file(&ctx_alpha, file_png.clone(), 1).unwrap();
        let mut enc = ZenEncoder::create_jpeg_libjpeg_turbo_style(
            &ctx_alpha,
            io,
            Some(85),
            None,
            None,
            Some(white.clone()),
        )
        .unwrap();
        enc.write_frame(&ctx_alpha, &preset_dummy, key_alpha, &[]).unwrap();
        let _ = Box::new(enc).into_io().unwrap();
        std::fs::metadata(&file_png).unwrap().len() as usize
    });
    drop(ctx_alpha);
    let _ = std::fs::remove_file(&file_bmp);
    let _ = std::fs::remove_file(&file_png);
}
