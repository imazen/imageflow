/// Color conversion roundtrip and end-to-end linear-light matte compositing tests.
use linear_srgb::default::{linear_to_srgb, srgb_u8_to_linear};

fn linear_to_srgb_u8(v: f32) -> u8 {
    (linear_to_srgb(v).clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// Ensure converting every sRGB u8 level to linear f32 and back is lossless (0 error).
#[test]
fn test_srgb_linear_roundtrip() {
    let mut errors = 0u32;
    let mut max_error = 0i32;

    for original in 0u8..=255u8 {
        let linear = srgb_u8_to_linear(original);
        let roundtrip = linear_to_srgb_u8(linear);
        let diff = (roundtrip as i32 - original as i32).abs();
        if diff > 0 {
            errors += 1;
            max_error = max_error.max(diff);
        }
    }

    assert_eq!(
        errors, 0,
        "sRGB->linear->sRGB roundtrip must be lossless! {} values failed, max error {}",
        errors, max_error
    );
}

/// Build a minimal valid PNG file with RGBA pixels.
/// Uses zenflate for deflate compression of the raw scanlines.
fn build_rgba_png(w: u32, h: u32, pixels: &[u8]) -> Vec<u8> {
    assert_eq!(pixels.len(), (w * h * 4) as usize);

    let mut buf = Vec::new();
    buf.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    fn write_chunk(buf: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
        buf.extend_from_slice(&(data.len() as u32).to_be_bytes());
        buf.extend_from_slice(chunk_type);
        buf.extend_from_slice(data);
        let mut crc_data = Vec::with_capacity(4 + data.len());
        crc_data.extend_from_slice(chunk_type);
        crc_data.extend_from_slice(data);
        let crc = png_crc32(&crc_data);
        buf.extend_from_slice(&crc.to_be_bytes());
    }

    fn png_crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFFFFFF;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xEDB88320;
                } else {
                    crc >>= 1;
                }
            }
        }
        crc ^ 0xFFFFFFFF
    }

    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    write_chunk(&mut buf, b"IHDR", &ihdr);

    let mut raw_scanlines = Vec::new();
    for y in 0..h as usize {
        raw_scanlines.push(0u8);
        raw_scanlines.extend_from_slice(&pixels[y * w as usize * 4..(y + 1) * w as usize * 4]);
    }
    let compressed =
        zenflate::zlib_compress(&raw_scanlines, zenflate::CompressionLevel::balanced()).unwrap();
    write_chunk(&mut buf, b"IDAT", &compressed);
    write_chunk(&mut buf, b"IEND", &[]);
    buf
}

/// Test that matte compositing during scaling produces correct RGB values without
/// double-division by alpha.
#[test]
fn test_matte_compositing_no_double_division() {
    use imageflow_core::Context;
    crate::common::test_init();

    let w = 10u32;
    let h = 10u32;
    let alpha = 128u8;
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..w * h {
        pixels.extend_from_slice(&[255, 0, 0, alpha]);
    }
    let png_bytes = build_rgba_png(w, h, &pixels);

    let steps = vec![
        imageflow_types::Node::Decode { io_id: 0, commands: None },
        imageflow_types::Node::Resample2D {
            w: 5,
            h: 5,
            hints: Some(imageflow_types::ResampleHints {
                background_color: Some(imageflow_types::Color::Srgb(
                    imageflow_types::ColorSrgb::Hex("FFFFFFFF".to_owned()),
                )),
                ..imageflow_types::ResampleHints::new()
            }),
        },
        imageflow_types::Node::Encode {
            io_id: 1,
            preset: imageflow_types::EncoderPreset::Lodepng { maximum_deflate: None },
        },
    ];

    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, png_bytes).unwrap();
    ctx.add_output_buffer(1).unwrap();
    let execute = imageflow_types::Execute001 {
        job_options: None,
        graph_recording: None,
        security: None,
        framewise: imageflow_types::Framewise::Steps(steps),
    };
    ctx.execute_1(execute).unwrap();
    let output_bytes = ctx.take_output_buffer(1).unwrap();

    let result = crate::common::decode_png_rgba32(output_bytes.as_slice());
    let out_w = result.width;
    let out_h = result.height;
    let out_pixels = result.buffer;

    let alpha_f = alpha as f32 / 255.0;
    let linear_red = srgb_u8_to_linear(255);
    let expected_r = linear_to_srgb_u8(alpha_f * linear_red + (1.0 - alpha_f) * 1.0);
    let expected_g = linear_to_srgb_u8(1.0 - alpha_f);
    let expected_b = expected_g;

    let mut max_r_diff = 0i32;
    let mut max_g_diff = 0i32;
    let mut max_b_diff = 0i32;

    for y in 0..out_h {
        for x in 0..out_w {
            let px = &out_pixels[y * out_w + x];
            max_r_diff = max_r_diff.max((px.r as i32 - expected_r as i32).abs());
            max_g_diff = max_g_diff.max((px.g as i32 - expected_g as i32).abs());
            max_b_diff = max_b_diff.max((px.b as i32 - expected_b as i32).abs());
        }
    }

    assert!(
        max_r_diff <= 2 && max_g_diff <= 2 && max_b_diff <= 2,
        "Matte compositing produced wrong RGB values! Max diffs: R={}, G={}, B={}",
        max_r_diff,
        max_g_diff,
        max_b_diff
    );
}

/// Test that fully-transparent pixels become the matte color after compositing.
#[test]
fn test_matte_compositing_fully_transparent_pixels() {
    use imageflow_core::Context;
    crate::common::test_init();

    let w = 4u32;
    let h = 4u32;
    let pixels = vec![0u8; (w * h * 4) as usize];
    let png_bytes = build_rgba_png(w, h, &pixels);

    let steps = vec![
        imageflow_types::Node::Decode { io_id: 0, commands: None },
        imageflow_types::Node::Resample2D {
            w: 2,
            h: 2,
            hints: Some(imageflow_types::ResampleHints {
                background_color: Some(imageflow_types::Color::Srgb(
                    imageflow_types::ColorSrgb::Hex("FF0000FF".to_owned()),
                )),
                ..imageflow_types::ResampleHints::new()
            }),
        },
        imageflow_types::Node::Encode {
            io_id: 1,
            preset: imageflow_types::EncoderPreset::Lodepng { maximum_deflate: None },
        },
    ];

    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, png_bytes).unwrap();
    ctx.add_output_buffer(1).unwrap();
    let execute = imageflow_types::Execute001 {
        job_options: None,
        graph_recording: None,
        security: None,
        framewise: imageflow_types::Framewise::Steps(steps),
    };
    ctx.execute_1(execute).unwrap();
    let output_bytes = ctx.take_output_buffer(1).unwrap();

    let result = crate::common::decode_png_rgba32(output_bytes.as_slice());
    let mut max_r_diff = 0i32;
    let mut max_g_diff = 0i32;
    let mut max_b_diff = 0i32;
    let mut max_a_diff = 0i32;

    for px in &result.buffer {
        max_r_diff = max_r_diff.max((px.r as i32 - 255).abs());
        max_g_diff = max_g_diff.max((px.g as i32).abs());
        max_b_diff = max_b_diff.max((px.b as i32).abs());
        max_a_diff = max_a_diff.max((px.a as i32 - 255).abs());
    }

    assert!(
        max_r_diff <= 2 && max_g_diff <= 2 && max_b_diff <= 2 && max_a_diff <= 2,
        "Fully-transparent pixels should become the matte color! Max diffs: R={}, G={}, B={}, A={}",
        max_r_diff,
        max_g_diff,
        max_b_diff,
        max_a_diff
    );
}

/// Test matte compositing with mixed alpha values in a single image.
#[test]
fn test_matte_compositing_mixed_alpha() {
    use imageflow_core::Context;
    crate::common::test_init();

    let w = 40u32;
    let h = 10u32;
    let alphas: [u8; 4] = [0, 85, 170, 255];
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..h {
        for x in 0..w {
            let band = (x / 10) as usize;
            pixels.extend_from_slice(&[0, 255, 0, alphas[band]]);
        }
    }
    let png_bytes = build_rgba_png(w, h, &pixels);

    let steps = vec![
        imageflow_types::Node::Decode { io_id: 0, commands: None },
        imageflow_types::Node::Resample2D {
            w: 20,
            h: 5,
            hints: Some(imageflow_types::ResampleHints {
                background_color: Some(imageflow_types::Color::Srgb(
                    imageflow_types::ColorSrgb::Hex("0000FFFF".to_owned()),
                )),
                ..imageflow_types::ResampleHints::new()
            }),
        },
        imageflow_types::Node::Encode {
            io_id: 1,
            preset: imageflow_types::EncoderPreset::Lodepng { maximum_deflate: None },
        },
    ];

    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, png_bytes).unwrap();
    ctx.add_output_buffer(1).unwrap();
    let execute = imageflow_types::Execute001 {
        job_options: None,
        graph_recording: None,
        security: None,
        framewise: imageflow_types::Framewise::Steps(steps),
    };
    ctx.execute_1(execute).unwrap();
    let output_bytes = ctx.take_output_buffer(1).unwrap();

    let result = crate::common::decode_png_rgba32(output_bytes.as_slice());
    let out_w = result.width;
    let out_pixels = result.buffer;

    let matte_b_linear = srgb_u8_to_linear(255u8);
    let fg_g_linear = srgb_u8_to_linear(255u8);
    let mid_row = result.height / 2;

    for (band, &alpha) in alphas.iter().enumerate() {
        let center_x = band * 5 + 2;
        let px = &out_pixels[mid_row * out_w + center_x];
        let alpha_f = alpha as f32 / 255.0;

        let exp_r = linear_to_srgb_u8(0.0);
        let exp_g = linear_to_srgb_u8(fg_g_linear * alpha_f);
        let exp_b = linear_to_srgb_u8(matte_b_linear * (1.0 - alpha_f));

        let r_diff = (px.r as i32 - exp_r as i32).abs();
        let g_diff = (px.g as i32 - exp_g as i32).abs();
        let b_diff = (px.b as i32 - exp_b as i32).abs();

        assert!(
            r_diff <= 2 && g_diff <= 2 && b_diff <= 2 && px.a >= 253,
            "alpha={alpha}: got ({},{},{},{}) expected ({},{},{},255)",
            px.r,
            px.g,
            px.b,
            px.a,
            exp_r,
            exp_g,
            exp_b
        );
    }
}
