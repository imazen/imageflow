//! Regression tests for bugs and testing gaps identified by the quirks audit.
//!
//! Covers correctness, DoS/hang guards, MutProtect fan-out safety across every
//! mutating node, RIAPI parsing/layout/srcset/warning propagation, and error
//! status codes.

use crate::common::decode_png_rgba32;
use imageflow_core::{Context, ErrorCategory};
use imageflow_types as s;
use std::collections::HashMap;

fn encode_rgba_png(w: u32, h: u32, pixels: &[rgb::RGBA8]) -> Vec<u8> {
    zenpng::encode_rgba8(w, h, bytemuck::cast_slice(pixels)).expect("encode_rgba8").into_vec()
}

fn make_solid_png(w: u32, h: u32, rgba: [u8; 4]) -> Vec<u8> {
    let pixels: Vec<rgb::RGBA8> =
        vec![rgb::RGBA8::new(rgba[0], rgba[1], rgba[2], rgba[3]); (w * h) as usize];
    encode_rgba_png(w, h, &pixels)
}

fn make_gradient_png(w: u32, h: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let r = ((x * 255) / w.max(1)) as u8;
            let g = ((y * 255) / h.max(1)) as u8;
            let b = (((x + y) * 127) / (w + h).max(1)) as u8;
            pixels.push(rgb::RGBA8::new(r, g, b, 255));
        }
    }
    encode_rgba_png(w, h, &pixels)
}

fn run_command_string_job(
    input: &[u8],
    cmd: &str,
    watermarks: Option<Vec<s::Watermark>>,
) -> Result<(Vec<u8>, s::JobResult), imageflow_core::FlowError> {
    let mut ctx = Context::create().unwrap();
    ctx.add_copied_input_buffer(0, input).unwrap();
    ctx.add_output_buffer(1).unwrap();
    let payload = ctx.execute_1(s::Execute001 {
        framewise: s::Framewise::Steps(vec![s::Node::CommandString {
            kind: s::CommandStringKind::ImageResizer4,
            value: cmd.to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks,
        }]),
        security: None,
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
    })?;
    let job_result = match payload {
        s::ResponsePayload::JobResult(r) => r,
        other => panic!("expected JobResult, got {other:?}"),
    };
    let out = ctx.take_output_buffer(1).unwrap();
    Ok((out, job_result))
}

/// Build a minimal valid 3-frame animated GIF89a (4x4, 3 frames).
fn make_3_frame_gif() -> Vec<u8> {
    let mut buf = Vec::new();
    // Header + Logical Screen Descriptor (4x4, GCT 2 colors)
    buf.extend_from_slice(b"GIF89a");
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.extend_from_slice(&4u16.to_le_bytes());
    buf.push(0x80); // GCT flag, 2 colors
    buf.push(0); // bg color
    buf.push(0); // aspect
                 // Global color table: red, blue
    buf.extend_from_slice(&[255, 0, 0, 0, 0, 255]);
    // Netscape looping extension
    buf.extend_from_slice(&[
        0x21, 0xFF, 0x0B, b'N', b'E', b'T', b'S', b'C', b'A', b'P', b'E', b'2', b'.', b'0', 0x03,
        0x01, 0x00, 0x00, 0x00,
    ]);
    for color_idx in [0u8, 1, 0] {
        // Graphic Control Extension (delay 100ms)
        buf.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00, 10, 0, 0, 0]);
        // Image Descriptor (4x4 at 0,0)
        buf.push(0x2C);
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.push(0x00);
        // LZW min code size = 2; 16 pixels of `color_idx`
        // Clear code (4), 16 literals of color_idx (0 or 1), EOI (5)
        // Bit-pack with 3-bit codes (no table overflow since we re-emit clear every 3? Better:
        // pack clear(4), pixel, pixel, clear(4), ... so code size stays 3 bits!).
        buf.push(2);
        let mut bits: u32 = 0;
        let mut nbits: u32 = 0;
        let mut lzw = Vec::new();
        let mut push_code = |code: u32| {
            bits |= code << nbits;
            nbits += 3;
            while nbits >= 8 {
                lzw.push((bits & 0xFF) as u8);
                bits >>= 8;
                nbits -= 8;
            }
        };
        push_code(4); // Clear
        for i in 0..16 {
            if i > 0 && i % 2 == 0 {
                push_code(4); // Clear before code size grows past 3 bits
            }
            push_code(u32::from(color_idx));
        }
        push_code(5); // EOI
        if nbits > 0 {
            lzw.push((bits & 0xFF) as u8);
        }
        buf.push(lzw.len() as u8);
        buf.extend_from_slice(&lzw);
        buf.push(0x00); // block terminator
    }
    buf.push(0x3B); // trailer
    buf
}

/// Inject an APP1 EXIF orientation tag (TIFF little-endian, tag 0x0112) right after JPEG SOI.
fn inject_exif_orientation_jpeg(jpeg: &[u8], orientation: u16) -> Vec<u8> {
    assert!(jpeg.len() >= 2 && jpeg[0] == 0xFF && jpeg[1] == 0xD8);
    let mut exif = Vec::new();
    exif.extend_from_slice(b"Exif\0\0");
    // TIFF header: little-endian "II", magic 42, IFD0 offset 8
    exif.extend_from_slice(b"II");
    exif.extend_from_slice(&42u16.to_le_bytes());
    exif.extend_from_slice(&8u32.to_le_bytes());
    // IFD0: 1 entry
    exif.extend_from_slice(&1u16.to_le_bytes());
    // Tag 0x0112 (Orientation), type 3 (SHORT), count 1, value = orientation
    exif.extend_from_slice(&0x0112u16.to_le_bytes());
    exif.extend_from_slice(&3u16.to_le_bytes());
    exif.extend_from_slice(&1u32.to_le_bytes());
    exif.extend_from_slice(&orientation.to_le_bytes());
    exif.extend_from_slice(&0u16.to_le_bytes());
    // Next IFD offset = 0
    exif.extend_from_slice(&0u32.to_le_bytes());

    let seg_len = (exif.len() + 2) as u16;
    let mut out = Vec::with_capacity(jpeg.len() + exif.len() + 4);
    out.extend_from_slice(&jpeg[..2]);
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&seg_len.to_be_bytes());
    out.extend_from_slice(&exif);
    out.extend_from_slice(&jpeg[2..]);
    out
}

// =============================================================================
// W1: Red-dot watermark on <=3px images must not hang
// =============================================================================

#[test]
fn quirk_w1_watermark_red_dot_small_images_do_not_hang() {
    for (w, h) in [(1, 1), (2, 2), (3, 3), (3, 10), (10, 3)] {
        let png = make_solid_png(w, h, [10, 20, 30, 255]);
        let (out, _) = run_command_string_job(&png, "watermark_red_dot=true&format=png", None)
            .unwrap_or_else(|e| panic!("w={w}, h={h} failed: {e}"));
        let decoded = decode_png_rgba32(&out);
        assert_eq!((decoded.width as u32, decoded.height as u32), (w, h));
        // No red dot should be drawn on <=3px dimension images.
        assert_eq!(decoded.buffer[0], rgb::RGBA8::new(10, 20, 30, 255));
    }

    // 4x4 must still draw the 3x3 red dot in the bottom-right corner.
    let png4 = make_solid_png(4, 4, [10, 20, 30, 255]);
    let (out4, _) = run_command_string_job(&png4, "watermark_red_dot=true&format=png", None)
        .expect("4x4 red dot");
    let dec4 = decode_png_rgba32(&out4);
    assert_eq!(dec4.buffer[0], rgb::RGBA8::new(10, 20, 30, 255));
    assert_eq!(dec4.buffer[3 * 4 + 3], rgb::RGBA8::new(255, 0, 0, 255));
}

// =============================================================================
// W6: graph_recording must be gated by allow_io_filename
// =============================================================================

#[test]
fn quirk_w6_graph_recording_blocked_without_allow_io_filename() {
    let mut ctx = Context::create().unwrap();
    // Default security denies filename IO.
    assert_eq!(ctx.current_security().allow_io_filename, Some(false));
    ctx.debug_job_id = 987_654_321;
    ctx.add_output_buffer(1).unwrap();
    let res = ctx.execute_1(s::Execute001 {
        framewise: s::Framewise::Steps(vec![
            s::Node::CreateCanvas {
                w: 8,
                h: 8,
                format: s::PixelFormat::Bgra32,
                color: s::Color::Srgb(s::ColorSrgb::Hex("112233FF".to_owned())),
            },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
            },
        ]),
        security: None,
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::debug_defaults()),
    });
    assert!(res.is_ok(), "job should succeed with graph_recording ignored: {res:?}");
    let dot_path = std::path::Path::new("job_987654321_graph_version_0.dot");
    assert!(!dot_path.exists(), "graph_recording wrote .dot file despite allow_io_filename=false");
}

// =============================================================================
// W7: Fan-out MutProtect matrix across EVERY mutating node (both edge orders)
// =============================================================================

fn run_fanout_case(
    name: &str,
    mutating_node: s::Node,
    mutator_first: bool,
    extra_io: Option<&[u8]>,
) {
    let mut ctx = Context::create().unwrap();
    let src = make_gradient_png(16, 16);
    ctx.add_copied_input_buffer(0, &src).unwrap();
    if let Some(bytes) = extra_io {
        ctx.add_copied_input_buffer(10, bytes).unwrap();
    }
    ctx.add_output_buffer(1).unwrap();
    ctx.add_output_buffer(2).unwrap();

    let mut nodes: HashMap<String, s::Node> = HashMap::new();
    nodes.insert("0".into(), s::Node::Decode { io_id: 0, commands: None });
    nodes.insert("1".into(), mutating_node);
    nodes.insert(
        "2".into(),
        s::Node::Encode { io_id: 1, preset: s::EncoderPreset::Lodepng { maximum_deflate: None } },
    );
    nodes.insert(
        "3".into(),
        s::Node::Encode { io_id: 2, preset: s::EncoderPreset::Lodepng { maximum_deflate: None } },
    );

    let edges = if mutator_first {
        vec![
            s::Edge { from: 0, to: 1, kind: s::EdgeKind::Input },
            s::Edge { from: 1, to: 3, kind: s::EdgeKind::Input },
            s::Edge { from: 0, to: 2, kind: s::EdgeKind::Input },
        ]
    } else {
        vec![
            s::Edge { from: 0, to: 2, kind: s::EdgeKind::Input },
            s::Edge { from: 0, to: 1, kind: s::EdgeKind::Input },
            s::Edge { from: 1, to: 3, kind: s::EdgeKind::Input },
        ]
    };

    ctx.execute_1(s::Execute001 {
        framewise: s::Framewise::Graph(s::Graph { nodes, edges }),
        security: None,
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
    })
    .unwrap_or_else(|e| panic!("fan-out failed for {name} (mutator_first={mutator_first}): {e}"));

    let orig_bytes = ctx.take_output_buffer(1).unwrap();
    let mut_bytes = ctx.take_output_buffer(2).unwrap();
    let orig_dec = decode_png_rgba32(&orig_bytes);
    let src_dec = decode_png_rgba32(&src);
    assert_eq!(
        orig_dec.buffer, src_dec.buffer,
        "fan-out mutated sibling original output for {name} (mutator_first={mutator_first})"
    );
    assert!(!mut_bytes.is_empty());
}

#[test]
fn quirk_w7_mutating_nodes_fanout_matrix_both_orders() {
    let wm_png = make_solid_png(4, 4, [255, 0, 0, 200]);
    let cases: Vec<(&str, s::Node, Option<&[u8]>)> = vec![
        (
            "fill_rect",
            s::Node::FillRect {
                x1: 0,
                y1: 0,
                x2: 8,
                y2: 8,
                color: s::Color::Srgb(s::ColorSrgb::Hex("FF0000FF".into())),
            },
            None,
        ),
        ("color_filter_invert", s::Node::ColorFilterSrgb(s::ColorFilterSrgb::Invert), None),
        ("color_filter_alpha", s::Node::ColorFilterSrgb(s::ColorFilterSrgb::Alpha(0.5)), None),
        ("crop", s::Node::Crop { x1: 0, y1: 0, x2: 8, y2: 8 }, None),
        (
            "round_corners",
            s::Node::RoundImageCorners {
                radius: s::RoundCornersMode::Pixels(4.0),
                background_color: s::Color::Transparent,
            },
            None,
        ),
        (
            "white_balance",
            s::Node::WhiteBalanceHistogramAreaThresholdSrgb { threshold: None },
            None,
        ),
        ("flip_h", s::Node::FlipH, None),
        ("flip_v", s::Node::FlipV, None),
        ("rotate_180", s::Node::Rotate180, None),
        (
            "watermark",
            s::Node::Watermark(s::Watermark {
                io_id: 10,
                fit_mode: Some(s::WatermarkConstraintMode::Within),
                fit_box: Some(s::WatermarkConstraintBox::ImageMargins {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                }),
                gravity: None,
                opacity: Some(0.5),
                hints: None,
                min_canvas_width: None,
                min_canvas_height: None,
            }),
            Some(&wm_png),
        ),
    ];

    for (name, node, extra) in cases {
        run_fanout_case(name, node.clone(), true, extra);
        run_fanout_case(name, node, false, extra);
    }
}

// =============================================================================
// W8: White balance on solid / single-color images must not turn pixels to 255
// =============================================================================

#[test]
fn quirk_w8_white_balance_preserves_solid_and_empty_channels() {
    for color in [[0, 0, 0, 255], [128, 128, 128, 255], [255, 128, 0, 255]] {
        let png = make_solid_png(16, 16, color);
        let (out, _) =
            run_command_string_job(&png, "a.balancewhite=true&format=png", None).unwrap();
        let dec = decode_png_rgba32(&out);
        for px in &dec.buffer {
            assert_eq!(
                [px.r, px.g, px.b, px.a],
                color,
                "solid color {color:?} was corrupted by white balance"
            );
        }
    }

    // Red/green gradient with constant blue=0 must keep blue=0 everywhere.
    let mut pixels = Vec::with_capacity(16 * 16);
    for y in 0..16u32 {
        for x in 0..16u32 {
            pixels.push(rgb::RGBA8::new((x * 17) as u8, (y * 17) as u8, 0, 255));
        }
    }
    let png = encode_rgba_png(16, 16, &pixels);
    let (out, _) = run_command_string_job(&png, "a.balancewhite=true&format=png", None).unwrap();
    let dec = decode_png_rgba32(&out);
    assert!(dec.buffer.iter().all(|p| p.b == 0), "empty blue channel turned non-zero");
}

// =============================================================================
// W12 & W13: Watermark hints forwarded; min_canvas_width exact match & overflow
// =============================================================================

#[test]
fn quirk_w12_w13_watermark_hints_and_min_canvas() {
    let base = make_solid_png(100, 100, [0, 0, 0, 255]);
    // Checkerboard watermark so different resampling filters/sharpening produce visibly different pixels.
    let mut wm_px = Vec::with_capacity(20 * 20);
    for y in 0..20 {
        for x in 0..20 {
            let c = if (x + y) % 2 == 0 { 255 } else { 20 };
            wm_px.push(rgb::RGBA8::new(c, c, c, 255));
        }
    }
    let wm = encode_rgba_png(20, 20, &wm_px);

    let run_wm = |hints: Option<s::ResampleHints>, min_w: Option<u32>| -> Vec<u8> {
        let mut ctx = Context::create().unwrap();
        ctx.add_copied_input_buffer(0, &base).unwrap();
        ctx.add_copied_input_buffer(10, &wm).unwrap();
        ctx.add_output_buffer(1).unwrap();
        ctx.execute_1(s::Execute001 {
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Watermark(s::Watermark {
                    io_id: 10,
                    fit_mode: Some(s::WatermarkConstraintMode::Fit),
                    fit_box: Some(s::WatermarkConstraintBox::ImageMargins {
                        left: 10,
                        top: 10,
                        right: 10,
                        bottom: 10,
                    }),
                    gravity: None,
                    opacity: None,
                    hints,
                    min_canvas_width: min_w,
                    min_canvas_height: min_w,
                }),
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
                },
            ]),
            security: None,
            job_options: None,
            graph_recording: Some(s::Build001GraphRecording::off()),
        })
        .unwrap();
        ctx.take_output_buffer(1).unwrap()
    };

    // W12: hints must affect rendered watermark.
    let out_nearest = run_wm(
        Some(s::ResampleHints {
            up_filter: Some(s::Filter::Fastest),
            down_filter: Some(s::Filter::Fastest),
            sharpen_percent: None,
            scaling_colorspace: None,
            background_color: None,
            resample_when: None,
            sharpen_when: None,
        }),
        None,
    );
    let out_lanczos_sharp = run_wm(
        Some(s::ResampleHints {
            up_filter: Some(s::Filter::LanczosSharp),
            down_filter: Some(s::Filter::LanczosSharp),
            sharpen_percent: Some(50.0),
            scaling_colorspace: None,
            background_color: None,
            resample_when: None,
            sharpen_when: None,
        }),
        None,
    );
    assert_ne!(
        decode_png_rgba32(&out_nearest).buffer,
        decode_png_rgba32(&out_lanczos_sharp).buffer,
        "Watermark.hints had no effect on rendered output"
    );

    // W13: min_canvas_width == 100 on 100x100 canvas must draw watermark.
    let out_exact = run_wm(None, Some(100));
    assert!(
        decode_png_rgba32(&out_exact).buffer.iter().any(|p| p.r > 0),
        "min_canvas_width=100 skipped 100x100 canvas"
    );

    // W13: u32::MAX must NOT wrap negative as i32 and pass.
    let out_overflow = run_wm(None, Some(u32::MAX));
    assert!(
        decode_png_rgba32(&out_overflow).buffer.iter().all(|p| p.r == 0),
        "min_canvas_width=u32::MAX wrapped negative and drew watermark"
    );
}

// =============================================================================
// W15 & W16: region_percent thin regions & region outside opaque image
// =============================================================================

#[test]
fn quirk_w15_region_percent_thin_region_rounds_to_1px() {
    let mut ctx = Context::create().unwrap();
    let src = make_solid_png(100, 100, [10, 20, 30, 255]);
    ctx.add_copied_input_buffer(0, &src).unwrap();
    ctx.add_output_buffer(1).unwrap();
    ctx.execute_1(s::Execute001 {
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id: 0, commands: None },
            s::Node::RegionPercent {
                x1: 50.0,
                y1: 50.0,
                x2: 50.1,
                y2: 50.1,
                background_color: s::Color::Transparent,
            },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
            },
        ]),
        security: None,
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
    })
    .expect("thin region_percent should succeed by rounding up to 1x1");
    let dec = decode_png_rgba32(&ctx.take_output_buffer(1).unwrap());
    assert_eq!((dec.width, dec.height), (1, 1));
}

#[test]
fn quirk_w16_region_outside_opaque_image_uses_transparent_bg() {
    let mut ctx = Context::create().unwrap();
    // Create an opaque Bgr32 canvas, then select a region completely outside it with transparent bg.
    ctx.add_output_buffer(1).unwrap();
    ctx.execute_1(s::Execute001 {
        framewise: s::Framewise::Steps(vec![
            s::Node::CreateCanvas {
                w: 10,
                h: 10,
                format: s::PixelFormat::Bgr32,
                color: s::Color::Srgb(s::ColorSrgb::Hex("FF0000FF".into())),
            },
            s::Node::Region {
                x1: 20,
                y1: 20,
                x2: 30,
                y2: 30,
                background_color: s::Color::Transparent,
            },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
            },
        ]),
        security: None,
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
    })
    .unwrap();
    let dec = decode_png_rgba32(&ctx.take_output_buffer(1).unwrap());
    assert_eq!((dec.width, dec.height), (10, 10));
    assert!(
        dec.buffer.iter().all(|p| p.a == 0),
        "region outside opaque image with transparent bg should have alpha=0, got {:?}",
        dec.buffer[0]
    );
}

// =============================================================================
// W17: srcset preserves mode and is order-independent
// =============================================================================

#[test]
fn quirk_w17_srcset_preserves_mode_and_order_independence() {
    let src = make_gradient_png(300, 200);
    let (out1, _) =
        run_command_string_job(&src, "w=50&h=50&mode=crop&srcset=2x&format=png", None).unwrap();
    let d1 = decode_png_rgba32(&out1);
    assert_eq!((d1.width, d1.height), (100, 100), "srcset=2x discarded mode=crop");

    let (out2, _) =
        run_command_string_job(&src, "srcset=fit-crop,50w,50h&format=png", None).unwrap();
    let (out3, _) =
        run_command_string_job(&src, "srcset=50w,50h,fit-crop&format=png", None).unwrap();
    let d2 = decode_png_rgba32(&out2);
    let d3 = decode_png_rgba32(&out3);
    assert_eq!((d2.width, d2.height), (50, 50), "fit-crop before dims was overwritten");
    assert_eq!((d3.width, d3.height), (50, 50));
}

// =============================================================================
// W18, U1, U3: s.invert, autorotate=false, sourceflip, warnings in JobResult
// =============================================================================

#[test]
fn quirk_w18_s_invert_and_sourceflip_work() {
    let src = make_solid_png(8, 8, [10, 100, 200, 255]);
    let (out, _) = run_command_string_job(&src, "s.invert=true&format=png", None).unwrap();
    let dec = decode_png_rgba32(&out);
    assert_eq!(dec.buffer[0], rgb::RGBA8::new(245, 155, 55, 255));

    // Left half red, right half blue; sourceflip=x must flip horizontally.
    let mut px = Vec::with_capacity(8 * 4);
    for _y in 0..4 {
        for x in 0..8 {
            px.push(if x < 4 {
                rgb::RGBA8::new(255, 0, 0, 255)
            } else {
                rgb::RGBA8::new(0, 0, 255, 255)
            });
        }
    }
    let asym = encode_rgba_png(8, 4, &px);
    let (flipped, _) = run_command_string_job(&asym, "sourceflip=x&format=png", None).unwrap();
    let fdec = decode_png_rgba32(&flipped);
    assert_eq!(fdec.buffer[0], rgb::RGBA8::new(0, 0, 255, 255));
    assert_eq!(fdec.buffer[7], rgb::RGBA8::new(255, 0, 0, 255));
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_w18_autorotate_false_disables_exif_rotation() {
    // Encode a 40x20 JPEG, inject EXIF orientation 6 (90 deg CW -> display 20x40).
    let png = make_gradient_png(40, 20);
    let (jpg, _) = run_command_string_job(&png, "format=jpg", None).unwrap();
    let oriented_jpg = inject_exif_orientation_jpeg(&jpg, 6);

    // Default autorotate=true -> 20x40
    let (rot_out, _) = run_command_string_job(&oriented_jpg, "format=png", None).unwrap();
    let rot_dec = decode_png_rgba32(&rot_out);
    assert_eq!((rot_dec.width, rot_dec.height), (20, 40));

    // autorotate=false -> stays 40x20
    let (raw_out, _) =
        run_command_string_job(&oriented_jpg, "autorotate=false&format=png", None).unwrap();
    let raw_dec = decode_png_rgba32(&raw_out);
    assert_eq!((raw_dec.width, raw_dec.height), (40, 20));
}

#[test]
fn quirk_u1_u3_riapi_warnings_surfaced_in_job_result() {
    let src = make_solid_png(16, 16, [10, 20, 30, 255]);

    // Clean querystring: warnings empty and omitted from JSON.
    let (_, clean_res) = run_command_string_job(&src, "w=8&h=8&format=png", None).unwrap();
    assert!(clean_res.warnings.is_empty());
    let clean_json = serde_json::to_string(&clean_res).unwrap();
    assert!(
        !clean_json.contains("\"warnings\""),
        "empty warnings should be omitted from serialized JSON: {clean_json}"
    );

    // Invalid width, negative non-90 rotate, and unsupported subsampling must all surface warnings.
    let (_, warn_res) =
        run_command_string_job(&src, "w=50px&rotate=-45&subsampling=420&format=png", None).unwrap();
    let keys: Vec<&str> = warn_res.warnings.iter().map(|w| w.key.as_str()).collect();
    assert!(keys.contains(&"w"), "missing warning for w=50px: {:?}", warn_res.warnings);
    assert!(keys.contains(&"rotate"), "missing warning for rotate=-45: {:?}", warn_res.warnings);
    assert!(
        keys.contains(&"subsampling"),
        "missing warning for subsampling=420: {:?}",
        warn_res.warnings
    );
}

// =============================================================================
// W19: Out-of-range frame returns HTTP 400 (ArgumentInvalid), not 500
// =============================================================================

#[test]
fn quirk_w19_out_of_range_frame_returns_400() {
    let gif = make_3_frame_gif();
    // Valid frame 2 succeeds
    let (ok_out, _) = run_command_string_job(&gif, "frame=2&format=png", None).unwrap();
    assert!(!ok_out.is_empty());

    for bad_frame in [3, 99] {
        let err = run_command_string_job(&gif, &format!("frame={bad_frame}&format=png"), None)
            .expect_err(&format!("frame={bad_frame} should fail"));
        assert_eq!(
            err.category(),
            ErrorCategory::ArgumentInvalid,
            "frame={bad_frame} returned {:?} instead of ArgumentInvalid (400): {err}",
            err.category()
        );
    }

    // Still image with frame=1 must also return 400.
    let png = make_solid_png(8, 8, [1, 2, 3, 255]);
    let err = run_command_string_job(&png, "frame=1&format=png", None).unwrap_err();
    assert_eq!(err.category(), ErrorCategory::ArgumentInvalid, "still frame=1: {err}");
}

// =============================================================================
// W21: create_canvas errors print actual height / pixel count
// =============================================================================

#[test]
fn quirk_w21_create_canvas_error_messages_show_right_numbers() {
    let mut ctx = Context::create().unwrap();
    ctx.add_output_buffer(1).unwrap();
    let err_h = ctx
        .execute_1(s::Execute001 {
            framewise: s::Framewise::Steps(vec![
                s::Node::CreateCanvas {
                    w: 5,
                    h: 0,
                    format: s::PixelFormat::Bgra32,
                    color: s::Color::Transparent,
                },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
                },
            ]),
            security: None,
            job_options: None,
            graph_recording: Some(s::Build001GraphRecording::off()),
        })
        .unwrap_err();
    let msg_h = err_h.to_string();
    assert!(msg_h.contains("height (0)"), "wrong height in error: {msg_h}");

    let mut ctx2 = Context::create().unwrap();
    ctx2.add_output_buffer(1).unwrap();
    let err_mp = ctx2
        .execute_1(s::Execute001 {
            framewise: s::Framewise::Steps(vec![
                s::Node::CreateCanvas {
                    w: 20_000,
                    h: 20_000,
                    format: s::PixelFormat::Bgra32,
                    color: s::Color::Transparent,
                },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
                },
            ]),
            security: None,
            job_options: None,
            graph_recording: Some(s::Build001GraphRecording::off()),
        })
        .unwrap_err();
    let msg_mp = err_mp.to_string();
    assert!(msg_mp.contains("20000x20000"), "wrong size in error: {msg_mp}");
}

// =============================================================================
// PR B: Codec, quality, orientation, AllowedFormats, and large-PNG packing quirks
// =============================================================================

/// Parse JPEG frame marker: returns `Some(0xC2)` for progressive SOF2, `Some(0xC0)` for baseline SOF0.
#[cfg(feature = "zen-codecs")]
fn jpeg_sof_marker(bytes: &[u8]) -> Option<u8> {
    let mut i = 0usize;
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
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            continue;
        }
        if matches!(marker, 0xC0..=0xC2) {
            return Some(marker);
        }
        if i + 2 > bytes.len() {
            break;
        }
        let len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if len < 2 || i + len > bytes.len() {
            break;
        }
        i += len;
    }
    None
}

/// Build a textured 96x96 photo-like RGBA image (sharp gradients + high-frequency detail)
/// so lossy codecs show clear quality/size/speed sensitivity.
#[cfg(feature = "zen-codecs")]
fn make_textured_png(w: u32, h: u32) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let r = (((x * 3 + y * 5) ^ (x.wrapping_mul(y) >> 2)) & 0xFF) as u8;
            let g = (((x * 7).wrapping_add(y * 11)) & 0xFF) as u8;
            let b = (((x.wrapping_mul(13) ^ y.wrapping_mul(17)) + (x ^ y)) & 0xFF) as u8;
            pixels.push(rgb::RGBA8::new(r, g, b, 255));
        }
    }
    encode_rgba_png(w, h, &pixels)
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_w2_jpeg_querystring_progressive_default_and_toggle() {
    let src = make_textured_png(64, 64);

    let (default_jpg, _) = run_command_string_job(&src, "format=jpg", None).unwrap();
    assert_eq!(
        jpeg_sof_marker(&default_jpg),
        Some(0xC2),
        "default format=jpg should emit progressive JPEG (SOF2)"
    );

    let (prog_jpg, _) =
        run_command_string_job(&src, "format=jpg&jpeg.progressive=true", None).unwrap();
    assert_eq!(
        jpeg_sof_marker(&prog_jpg),
        Some(0xC2),
        "format=jpg&jpeg.progressive=true should emit progressive JPEG (SOF2)"
    );

    let (base_jpg, _) =
        run_command_string_job(&src, "format=jpg&jpeg.progressive=false", None).unwrap();
    assert_eq!(
        jpeg_sof_marker(&base_jpg),
        Some(0xC0),
        "format=jpg&jpeg.progressive=false should emit baseline JPEG (SOF0)"
    );
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_w3_avif_and_jxl_quality_speed_distance_effort_hints_work() {
    let src = make_textured_png(64, 64);

    // AVIF: avif.quality & generic quality= must change output size monotonically.
    let (avif_q20, _) =
        run_command_string_job(&src, "format=avif&avif.quality=20&avif.speed=10", None).unwrap();
    let (avif_q90, _) =
        run_command_string_job(&src, "format=avif&avif.quality=90&avif.speed=10", None).unwrap();
    assert!(
        avif_q90.len() > avif_q20.len(),
        "avif.quality=90 ({}) should be larger than avif.quality=20 ({})",
        avif_q90.len(),
        avif_q20.len()
    );
    let (avif_gen_q20, _) =
        run_command_string_job(&src, "format=avif&quality=20&avif.speed=10", None).unwrap();
    let (avif_gen_q90, _) =
        run_command_string_job(&src, "format=avif&quality=90&avif.speed=10", None).unwrap();
    assert!(
        avif_gen_q90.len() > avif_gen_q20.len(),
        "format=avif&quality=90 ({}) should be larger than quality=20 ({})",
        avif_gen_q90.len(),
        avif_gen_q20.len()
    );
    let (avif_s4, _) =
        run_command_string_job(&src, "format=avif&avif.quality=60&avif.speed=4", None).unwrap();
    let (avif_s10, _) =
        run_command_string_job(&src, "format=avif&avif.quality=60&avif.speed=10", None).unwrap();
    assert_ne!(avif_s4, avif_s10, "avif.speed=4 vs 10 produced identical output");

    // JXL: jxl.quality, jxl.distance, jxl.effort, jxl.lossless, and generic quality= must all work.
    let (jxl_q20, _) = run_command_string_job(&src, "format=jxl&jxl.quality=20", None).unwrap();
    let (jxl_q90, _) = run_command_string_job(&src, "format=jxl&jxl.quality=90", None).unwrap();
    assert!(
        jxl_q90.len() > jxl_q20.len(),
        "jxl.quality=90 ({}) should be larger than jxl.quality=20 ({})",
        jxl_q90.len(),
        jxl_q20.len()
    );
    let (jxl_gen_q20, _) = run_command_string_job(&src, "format=jxl&quality=20", None).unwrap();
    let (jxl_gen_q90, _) = run_command_string_job(&src, "format=jxl&quality=90", None).unwrap();
    assert!(
        jxl_gen_q90.len() > jxl_gen_q20.len(),
        "format=jxl&quality=90 ({}) should be larger than quality=20 ({})",
        jxl_gen_q90.len(),
        jxl_gen_q20.len()
    );
    let (jxl_d4, _) = run_command_string_job(&src, "format=jxl&jxl.distance=4.0", None).unwrap();
    let (jxl_d05, _) = run_command_string_job(&src, "format=jxl&jxl.distance=0.5", None).unwrap();
    assert!(
        jxl_d05.len() > jxl_d4.len(),
        "jxl.distance=0.5 ({}) should be larger than distance=4.0 ({})",
        jxl_d05.len(),
        jxl_d4.len()
    );
    let (jxl_e1, _) =
        run_command_string_job(&src, "format=jxl&jxl.distance=1.5&jxl.effort=1", None).unwrap();
    let (jxl_e7, _) =
        run_command_string_job(&src, "format=jxl&jxl.distance=1.5&jxl.effort=7", None).unwrap();
    assert_ne!(jxl_e1, jxl_e7, "jxl.effort=1 vs 7 produced identical output");
    let (jxl_ll, _) = run_command_string_job(&src, "format=jxl&jxl.lossless=true", None).unwrap();
    let (jxl_roundtrip, _) = run_command_string_job(&jxl_ll, "format=png", None).unwrap();
    assert_eq!(
        decode_png_rgba32(&jxl_roundtrip).buffer,
        decode_png_rgba32(&src).buffer,
        "jxl.lossless=true did not round-trip pixels losslessly"
    );
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_w4_lossless_avif_succeeds_and_roundtrips() {
    let src = make_textured_png(32, 32);
    let (avif_ll, res) =
        run_command_string_job(&src, "lossless=true&format=avif", None).expect("lossless AVIF");
    assert_eq!(res.encodes[0].preferred_mime_type, "image/avif");
    let (roundtrip, _) = run_command_string_job(&avif_ll, "format=png", None).unwrap();
    assert_eq!(
        decode_png_rgba32(&roundtrip).buffer,
        decode_png_rgba32(&src).buffer,
        "lossless=true&format=avif did not round-trip pixels exactly"
    );
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_w5_auto_jpeg_uses_zenjpeg_jpegli() {
    let src = make_textured_png(64, 64);
    let (auto_bytes, auto_res) =
        run_command_string_job(&src, "qp=good&accept.webp=true", None).unwrap();
    assert_eq!(auto_res.encodes[0].preferred_mime_type, "image/jpeg");

    let (jpegli_bytes, _) =
        run_command_string_job(&src, "format=jpg&jpeg.li=true&qp=good", None).unwrap();
    assert_eq!(
        auto_bytes, jpegli_bytes,
        "Auto JPEG selection should encode with zenjpeg (jpegli) matching its selection premise"
    );
}

/// Build a tiny raw TIFF EXIF blob (no "Exif\0\0" prefix) with the given orientation tag.
#[cfg(feature = "zen-codecs")]
fn make_raw_tiff_exif(orientation: u16) -> Vec<u8> {
    let mut tiff = Vec::new();
    tiff.extend_from_slice(b"II");
    tiff.extend_from_slice(&42u16.to_le_bytes());
    tiff.extend_from_slice(&8u32.to_le_bytes());
    tiff.extend_from_slice(&1u16.to_le_bytes());
    tiff.extend_from_slice(&0x0112u16.to_le_bytes());
    tiff.extend_from_slice(&3u16.to_le_bytes());
    tiff.extend_from_slice(&1u32.to_le_bytes());
    tiff.extend_from_slice(&orientation.to_le_bytes());
    tiff.extend_from_slice(&0u16.to_le_bytes());
    tiff.extend_from_slice(&0u32.to_le_bytes());
    tiff
}

/// Inject a PNG `eXIf` chunk (raw TIFF payload) right before `IDAT`.
#[cfg(feature = "zen-codecs")]
fn inject_png_exif_chunk(png: &[u8], raw_tiff: &[u8]) -> Vec<u8> {
    // Simple IEEE CRC32 for PNG chunk.
    fn crc32(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in chunk_type.iter().chain(data.iter()) {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
    // Insert right after IHDR (8-byte sig + 4 len + 4 "IHDR" + 13 data + 4 crc = 33 bytes).
    let insert_at = 33;
    let mut out = Vec::with_capacity(png.len() + raw_tiff.len() + 12);
    out.extend_from_slice(&png[..insert_at]);
    out.extend_from_slice(&(raw_tiff.len() as u32).to_be_bytes());
    out.extend_from_slice(b"eXIf");
    out.extend_from_slice(raw_tiff);
    out.extend_from_slice(&crc32(b"eXIf", raw_tiff).to_be_bytes());
    out.extend_from_slice(&png[insert_at..]);
    out
}

/// Build an extended WebP (VP8X + VP8L + EXIF) with the given EXIF orientation.
#[cfg(feature = "zen-codecs")]
fn inject_webp_exif_chunk(webp: &[u8], raw_tiff: &[u8], w: u32, h: u32) -> Vec<u8> {
    // Extract the VP8 / VP8L payload chunk (starts at offset 12 after "RIFF" + size + "WEBP").
    let img_chunk = &webp[12..];
    let mut body = Vec::new();
    // VP8X chunk: flags (0x08 = EXIF), 3 reserved bytes, (w-1) 24-bit LE, (h-1) 24-bit LE
    body.extend_from_slice(b"VP8X");
    body.extend_from_slice(&10u32.to_le_bytes());
    body.push(0x08); // EXIF bit
    body.extend_from_slice(&[0, 0, 0]);
    let wm1 = (w - 1).to_le_bytes();
    let hm1 = (h - 1).to_le_bytes();
    body.extend_from_slice(&wm1[..3]);
    body.extend_from_slice(&hm1[..3]);
    // Original image bitstream chunk (padded to even length)
    body.extend_from_slice(img_chunk);
    if img_chunk.len() % 2 == 1 {
        body.push(0);
    }
    // EXIF chunk
    body.extend_from_slice(b"EXIF");
    body.extend_from_slice(&(raw_tiff.len() as u32).to_le_bytes());
    body.extend_from_slice(raw_tiff);
    if raw_tiff.len() % 2 == 1 {
        body.push(0);
    }

    let mut out = Vec::with_capacity(12 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((4 + body.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WEBP");
    out.extend_from_slice(&body);
    out
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_w10_exif_orientation_honored_for_png_and_webp() {
    let raw_tiff = make_raw_tiff_exif(6); // 90 deg CW: 40x20 -> 20x40

    // PNG with eXIf orientation 6
    let base_png = make_gradient_png(40, 20);
    let oriented_png = inject_png_exif_chunk(&base_png, &raw_tiff);
    let (rot_png, _) = run_command_string_job(&oriented_png, "format=png", None).unwrap();
    let dec_png = decode_png_rgba32(&rot_png);
    assert_eq!((dec_png.width, dec_png.height), (20, 40), "PNG EXIF orientation 6 ignored");
    let (no_rot_png, _) =
        run_command_string_job(&oriented_png, "autorotate=false&format=png", None).unwrap();
    let dec_no_rot_png = decode_png_rgba32(&no_rot_png);
    assert_eq!((dec_no_rot_png.width, dec_no_rot_png.height), (40, 20));

    // WebP with EXIF orientation 6
    let (base_webp, _) =
        run_command_string_job(&base_png, "format=webp&webp.lossless=true", None).unwrap();
    let oriented_webp = inject_webp_exif_chunk(&base_webp, &raw_tiff, 40, 20);
    let (rot_webp, _) = run_command_string_job(&oriented_webp, "format=png", None).unwrap();
    let dec_webp = decode_png_rgba32(&rot_webp);
    assert_eq!((dec_webp.width, dec_webp.height), (20, 40), "WebP EXIF orientation 6 ignored");
    let (no_rot_webp, _) =
        run_command_string_job(&oriented_webp, "autorotate=false&format=png", None).unwrap();
    let dec_no_rot_webp = decode_png_rgba32(&no_rot_webp);
    assert_eq!((dec_no_rot_webp.width, dec_no_rot_webp.height), (40, 20));
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_w34_lossless_keep_preserves_lossless_jxl_and_webp() {
    let src = make_textured_png(32, 32);

    // Lossless JXL source -> info reports lossless=true, lossless=keep stays lossless.
    let (jxl_ll, _) = run_command_string_job(&src, "format=jxl&lossless=true", None).unwrap();
    let mut ctx = Context::create().unwrap();
    ctx.add_copied_input_buffer(0, &jxl_ll).unwrap();
    let info = ctx.get_unscaled_unrotated_image_info(0).unwrap();
    assert!(info.lossless, "lossless JXL source reported lossless=false");

    let (jxl_kept, _) = run_command_string_job(&jxl_ll, "format=jxl&lossless=keep", None).unwrap();
    let (rt_jxl, _) = run_command_string_job(&jxl_kept, "format=png", None).unwrap();
    assert_eq!(decode_png_rgba32(&rt_jxl).buffer, decode_png_rgba32(&src).buffer);

    // Lossless WebP source -> lossless=keep stays lossless.
    let (webp_ll, _) = run_command_string_job(&src, "format=webp&lossless=true", None).unwrap();
    let (webp_kept, _) =
        run_command_string_job(&webp_ll, "format=webp&lossless=keep", None).unwrap();
    let (rt_webp, _) = run_command_string_job(&webp_kept, "format=png", None).unwrap();
    assert_eq!(decode_png_rgba32(&rt_webp).buffer, decode_png_rgba32(&src).buffer);
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_u4_manual_quality_consistently_wins_over_qp() {
    let src = make_textured_png(64, 64);

    for (label, low_cmd, override_cmd) in [
        ("jpeg_default", "format=jpg&qp=lowest", "format=jpg&qp=lowest&jpeg.quality=95"),
        (
            "jpeg_li",
            "format=jpg&jpeg.li=true&qp=lowest",
            "format=jpg&jpeg.li=true&qp=lowest&jpeg.quality=95",
        ),
        (
            "jpeg_turbo",
            "format=jpg&jpeg.turbo=true&qp=lowest",
            "format=jpg&jpeg.turbo=true&qp=lowest&jpeg.quality=95",
        ),
        ("webp", "format=webp&qp=lowest", "format=webp&qp=lowest&webp.quality=95"),
        (
            "avif",
            "format=avif&avif.speed=10&qp=lowest",
            "format=avif&avif.speed=10&qp=lowest&avif.quality=95",
        ),
        ("jxl", "format=jxl&qp=lowest", "format=jxl&qp=lowest&jxl.quality=95"),
    ] {
        let (low_out, _) = run_command_string_job(&src, low_cmd, None).unwrap();
        let (hi_out, _) = run_command_string_job(&src, override_cmd, None).unwrap();
        assert!(
            hi_out.len() > low_out.len(),
            "{label}: explicit manual quality did not override qp=lowest ({} vs {})",
            hi_out.len(),
            low_out.len()
        );
    }
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_u7_qp_dpr_affects_jpegli_webp_avif_and_jxl() {
    let src = make_textured_png(64, 64);
    for (label, base) in [
        ("jpegli", "format=jpg&jpeg.li=true&qp=good"),
        ("webp", "format=webp&qp=good"),
        ("avif", "format=avif&avif.speed=10&qp=good"),
        ("jxl", "format=jxl&qp=good"),
    ] {
        let (dpr1, _) = run_command_string_job(&src, &format!("{base}&qp.dpr=1"), None).unwrap();
        let (dpr4, _) = run_command_string_job(&src, &format!("{base}&qp.dpr=4"), None).unwrap();
        assert!(
            dpr1.len() > dpr4.len(),
            "{label}: qp.dpr=1 ({}) should produce higher quality / larger bytes than qp.dpr=4 ({})",
            dpr1.len(),
            dpr4.len()
        );
    }
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_u8_allowed_formats_subtraction_overrides_sets() {
    let expanded_web =
        s::AllowedFormats { web_safe: Some(true), jpeg: Some(false), ..s::AllowedFormats::none() }
            .expand_sets();
    assert_eq!(expanded_web.jpeg, Some(false));
    assert_eq!(expanded_web.png, Some(true));
    assert_eq!(expanded_web.gif, Some(true));

    let expanded_all =
        s::AllowedFormats { all: Some(true), jxl: Some(false), ..s::AllowedFormats::none() }
            .expand_sets();
    assert_eq!(expanded_all.jxl, Some(false));
    assert_eq!(expanded_all.avif, Some(true));

    // End-to-end: Auto with web_safe=true, jpeg=false must not produce JPEG.
    let src = make_textured_png(32, 32);
    let mut ctx = Context::create().unwrap();
    ctx.add_copied_input_buffer(0, &src).unwrap();
    ctx.add_output_buffer(1).unwrap();
    let payload = ctx
        .execute_1(s::Execute001 {
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Auto {
                        quality_profile: s::QualityProfile::Good,
                        quality_profile_dpr: None,
                        matte: None,
                        lossless: None,
                        allow: Some(s::AllowedFormats {
                            web_safe: Some(true),
                            jpeg: Some(false),
                            ..s::AllowedFormats::none()
                        }),
                    },
                },
            ]),
            security: None,
            job_options: None,
            graph_recording: Some(s::Build001GraphRecording::off()),
        })
        .unwrap();
    let s::ResponsePayload::JobResult(res) = payload else {
        panic!("expected JobResult");
    };
    assert_ne!(res.encodes[0].preferred_mime_type, "image/jpeg");
}

#[cfg(feature = "zen-codecs")]
#[test]
fn quirk_s1_large_bw_scan_png_keeps_sub_byte_packing_above_1mp() {
    // 1024x1040 = 1,064,960 pixels (> 1 MiPx PNG_STREAMING_PIXEL_THRESHOLD), pure 1-bit B&W pattern.
    let (w, h) = (1024u32, 1040u32);
    let mut pixels = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            let v = if ((x / 8) ^ (y / 8)) & 1 == 0 { 255 } else { 0 };
            pixels.push(rgb::RGBA8::new(v, v, v, 255));
        }
    }
    let src = encode_rgba_png(w, h, &pixels);
    let (out, _) = run_command_string_job(&src, "format=png", None).unwrap();
    // Parse PNG IHDR: bytes 24 = bit_depth, bytes 25 = color_type.
    assert!(out.len() > 26 && &out[..8] == b"\x89PNG\r\n\x1a\n");
    let bit_depth = out[24];
    let color_type = out[25];
    assert!(
        bit_depth < 8 || color_type == 3,
        "1.06 MP 1-bit B&W PNG lost sub-byte/palette packing: bit_depth={bit_depth}, color_type={color_type}, len={}",
        out.len()
    );
}
