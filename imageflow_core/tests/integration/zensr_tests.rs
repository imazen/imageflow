//! Integration tests for `zensr` ×4 neural super-resolution (`up.filter=sr`) and
//! `zenjpeg` neural JPEG artifact restoration (`jpeg.restore=fast|smart`).

use imageflow_core::{Context, ErrorKind};
use imageflow_types as s;

fn build_png_rgba(w: u32, h: u32, mut f: impl FnMut(u32, u32) -> [u8; 4]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            bytes.extend_from_slice(&f(x, y));
        }
    }
    zenpng::encode_rgba8(w, h, &bytes).expect("zenpng encode_rgba8").into_vec()
}

fn run_command(
    input: &[u8],
    command: &str,
    security: Option<s::ExecutionSecurity>,
) -> imageflow_core::Result<(u32, u32, Vec<rgb::RGBA8>)> {
    crate::common::test_init();
    let mut c = Context::create().unwrap();
    c.add_input_vector(0, input.to_vec()).unwrap();
    c.add_output_buffer(1).unwrap();
    let execute = s::Execute001 {
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
        security,
        framewise: s::Framewise::Steps(vec![s::Node::CommandString {
            kind: s::CommandStringKind::ImageResizer4,
            value: command.to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: None,
        }]),
    };
    c.execute_1(execute)?;
    let out = c.take_output_buffer(1).unwrap();
    let decoded = crate::common::decode_png_rgba32(&out);
    Ok((decoded.width as u32, decoded.height as u32, decoded.buffer))
}

/// Encode a synthetic detailed 128×128 image as a low-quality (q=25) JPEG so
/// blocking/ringing artifacts are clearly present for restoration testing.
fn build_low_q_jpeg(w: u32, h: u32, quality: i32) -> Vec<u8> {
    let png = build_png_rgba(w, h, |x, y| {
        let diag = ((x as i32 - y as i32).abs() < 6) as u8;
        let ring = (((x as f32 - w as f32 * 0.5).hypot(y as f32 - h as f32 * 0.5) * 0.5).sin()
            * 127.0
            + 128.0) as u8;
        let r = if diag == 1 { 245 } else { ring };
        let g = ((x * 2) % 255) as u8;
        let b = ((y * 2) % 255) as u8;
        [r, g, b, 255]
    });
    crate::common::test_init();
    let mut c = Context::create().unwrap();
    c.add_input_vector(0, png).unwrap();
    c.add_output_buffer(1).unwrap();
    let execute = s::Execute001 {
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        framewise: s::Framewise::Steps(vec![s::Node::CommandString {
            kind: s::CommandStringKind::ImageResizer4,
            value: format!("format=jpg&jpeg.quality={quality}"),
            decode: Some(0),
            encode: Some(1),
            watermarks: None,
        }]),
    };
    c.execute_1(execute).expect("encode low-q jpeg");
    c.take_output_buffer(1).unwrap()
}

#[test]
fn super_resolution_upscales_4x_and_2x_and_differs_from_ginseng() {
    let png = build_png_rgba(32, 32, |x, y| {
        let edge = if x + y > 32 { 235 } else { 25 };
        let stripe = if (x / 4) % 2 == 0 { 220 } else { 40 };
        [edge, stripe, ((x * 7 + y * 3) % 255) as u8, 255]
    });

    // Exact 4x neural SR upscale.
    let (w4, h4, sr4) = run_command(&png, "w=128&h=128&scale=both&up.filter=sr&format=png", None)
        .expect("4x SR upscale");
    assert_eq!((w4, h4), (128, 128));

    let (_, _, gin4) =
        run_command(&png, "w=128&h=128&scale=both&up.filter=ginseng&format=png", None)
            .expect("4x ginseng upscale");
    assert_ne!(sr4, gin4, "up.filter=sr must invoke neural SR instead of standard Ginseng");

    // 2x upscale (4x SR downscaled cleanly to 2x with Robidoux).
    let (w2, h2, sr2) = run_command(&png, "w=64&h=64&scale=both&up.filter=sr&format=png", None)
        .expect("2x SR upscale");
    assert_eq!((w2, h2), (64, 64));
    assert!(!sr2.is_empty());
}

#[test]
fn super_resolution_preserves_alpha_channel() {
    let png = build_png_rgba(24, 24, |x, _y| {
        if x < 12 {
            [240, 40, 40, 0] // fully transparent left half
        } else {
            [40, 220, 40, 255] // opaque right half
        }
    });

    let (w, h, out) = run_command(&png, "w=96&h=96&scale=both&up.filter=sr&format=png", None)
        .expect("SR with alpha");
    assert_eq!((w, h), (96, 96));

    // Far-left pixel must remain transparent; far-right pixel must remain opaque.
    let left_px = out[(48 * 96 + 8) as usize];
    let right_px = out[(48 * 96 + 88) as usize];
    assert!(left_px.a < 10, "expected transparent left side, got {left_px:?}");
    assert!(right_px.a > 245, "expected opaque right side, got {right_px:?}");
}

#[test]
fn super_resolution_enforces_megapixel_cap_and_rejects_downscale() {
    let png = build_png_rgba(40, 40, |x, y| [(x * 6) as u8, (y * 6) as u8, 128, 255]);

    // 40*40 = 1600 px > 0.001 MP (1000 px) -> SizeLimitExceeded / sr_input_pixels_exceeded.
    let mut cap = s::ExecutionSecurity::unspecified();
    cap.max_sr_input_megapixels = Some(0.001);
    let err = run_command(&png, "w=160&h=160&scale=both&up.filter=sr&format=png", Some(cap))
        .expect_err("input exceeding max_sr_input_megapixels must fail");
    assert_eq!(err.kind, ErrorKind::SizeLimitExceeded);
    assert_eq!(err.to_error_details().reason.as_deref(), Some("sr_input_pixels_exceeded"));

    // 0.0 disables SR completely.
    let mut disabled = s::ExecutionSecurity::unspecified();
    disabled.max_sr_input_megapixels = Some(0.0);
    let err0 = run_command(&png, "w=160&h=160&scale=both&up.filter=sr&format=png", Some(disabled))
        .expect_err("max_sr_input_megapixels=0.0 must disable SR");
    assert_eq!(err0.kind, ErrorKind::SizeLimitExceeded);
    assert_eq!(err0.to_error_details().reason.as_deref(), Some("sr_input_pixels_exceeded"));

    // Direct JSON Resample2D with down_filter: Filter::SuperRes when downscaling -> InvalidNodeParams.
    crate::common::test_init();
    let mut c = Context::create().unwrap();
    c.add_input_vector(0, png).unwrap();
    c.add_output_buffer(1).unwrap();
    let execute = s::Execute001 {
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id: 0, commands: None },
            s::Node::Resample2D {
                w: 20,
                h: 20,
                hints: Some(s::ResampleHints {
                    down_filter: Some(s::Filter::SuperRes),
                    ..Default::default()
                }),
            },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: Some(false) },
            },
        ]),
    };
    let err_down = c.execute_1(execute).expect_err("down_filter=SuperRes must fail");
    assert_eq!(err_down.kind, ErrorKind::InvalidNodeParams);
}

#[test]
fn jpeg_restoration_fast_and_smart_run_and_honor_security() {
    let jpeg = build_low_q_jpeg(128, 128, 25);

    let (w0, h0, off_px) =
        run_command(&jpeg, "jpeg.restore=off&format=png", None).expect("restore=off");
    let (w1, h1, fast_px) =
        run_command(&jpeg, "jpeg.restore=fast&format=png", None).expect("restore=fast");
    let (w2, h2, smart_px) =
        run_command(&jpeg, "jpeg.restore=smart&format=png", None).expect("restore=smart");
    assert_eq!((w0, h0), (128, 128));
    assert_eq!((w1, h1), (128, 128));
    assert_eq!((w2, h2), (128, 128));
    assert_ne!(off_px, fast_px, "jpeg.restore=fast should alter low-q JPEG pixels");
    assert_ne!(off_px, smart_px, "jpeg.restore=smart should alter low-q JPEG pixels");

    // Non-JPEG input with jpeg.restore=fast is a clean no-op.
    let png = build_png_rgba(32, 32, |x, y| [(x * 8) as u8, (y * 8) as u8, 200, 255]);
    let (_, _, png_off) = run_command(&png, "jpeg.restore=off&format=png", None).unwrap();
    let (_, _, png_fast) = run_command(&png, "jpeg.restore=fast&format=png", None).unwrap();
    assert_eq!(png_off, png_fast, "jpeg.restore on PNG must be a no-op");

    // Security denial (inline and monotonic trusted policy).
    let mut deny = s::ExecutionSecurity::unspecified();
    deny.allow_jpeg_restoration = Some(false);
    let err = run_command(&jpeg, "jpeg.restore=fast&format=png", Some(deny))
        .expect_err("allow_jpeg_restoration=false must reject restoration");
    assert_eq!(err.kind, ErrorKind::InvalidOperation);
    assert_eq!(err.to_error_details().reason.as_deref(), Some("jpeg_restoration_denied"));

    crate::common::test_init();
    let mut c = Context::create().unwrap();
    let mut trusted = s::ExecutionSecurity::sane_defaults();
    trusted.allow_jpeg_restoration = Some(false);
    c.set_trusted_policy(trusted).unwrap();
    c.add_input_vector(0, jpeg).unwrap();
    c.add_output_buffer(1).unwrap();
    let mut widen = s::ExecutionSecurity::unspecified();
    widen.allow_jpeg_restoration = Some(true);
    let execute = s::Execute001 {
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: Some(widen),
        framewise: s::Framewise::Steps(vec![s::Node::CommandString {
            kind: s::CommandStringKind::ImageResizer4,
            value: "jpeg.restore=fast&format=png".to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: None,
        }]),
    };
    let err_widen =
        c.execute_1(execute).expect_err("inline security must not widen allow_jpeg_restoration");
    assert_eq!(err_widen.kind, ErrorKind::InvalidArgument);
}
