//! Smart cropping integration tests (`zensally` + `zensally-micro`, imageflow#594).

use imageflow_core::{Context, ErrorKind};
use imageflow_types as s;

/// Build an uncompressed RGBA8 PNG of `(w, h)` from a per-pixel closure.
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
    input_png: &[u8],
    command: &str,
    security: Option<s::ExecutionSecurity>,
) -> imageflow_core::Result<(u32, u32, Vec<rgb::RGBA8>)> {
    crate::common::test_init();
    let mut c = Context::create().unwrap();
    c.add_input_vector(0, input_png.to_vec()).unwrap();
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

fn mean_rgb(pixels: &[rgb::RGBA8]) -> [f64; 3] {
    let n = pixels.len().max(1) as f64;
    let (mut r, mut g, mut b) = (0.0, 0.0, 0.0);
    for px in pixels {
        r += f64::from(px.r);
        g += f64::from(px.g);
        b += f64::from(px.b);
    }
    [r / n, g / n, b / n]
}

#[test]
fn manual_focus_rect_keeps_subject_in_frame() {
    // 360x120 wide image: left third bright red, middle gray, right third bright blue.
    let png = build_png_rgba(360, 120, |x, _y| {
        if x < 120 {
            [230, 30, 30, 255]
        } else if x < 240 {
            [120, 120, 120, 255]
        } else {
            [30, 40, 230, 255]
        }
    });

    // Focus on left red region (5..25% x, 20..80% y) -> square 80x80 output must be red-dominant.
    let (lw, lh, left_px) =
        run_command(&png, "w=80&h=80&c.focus=5,20,25,80&format=png", None).unwrap();
    assert_eq!((lw, lh), (80, 80));
    let left_mean = mean_rgb(&left_px);
    assert!(
        left_mean[0] > left_mean[2] + 80.0,
        "left focus rect should keep red region, got mean RGB {left_mean:?}"
    );

    // Focus on right blue region (75..95% x, 20..80% y) -> square 80x80 output must be blue-dominant.
    let (rw, rh, right_px) =
        run_command(&png, "w=80&h=80&c.focus=75,20,95,80&format=png", None).unwrap();
    assert_eq!((rw, rh), (80, 80));
    let right_mean = mean_rgb(&right_px);
    assert!(
        right_mean[2] > right_mean[0] + 80.0,
        "right focus rect should keep blue region, got mean RGB {right_mean:?}"
    );
}

#[test]
fn saliency_and_auto_focus_track_off_center_subject() {
    // 320x120 dark uniform canvas with a crisp high-contrast patterned orange/white subject on the far right.
    let png = build_png_rgba(320, 120, |x, y| {
        if (220..300).contains(&x) && (20..100).contains(&y) {
            if ((x / 8) + (y / 8)) % 2 == 0 {
                [255, 180, 20, 255]
            } else {
                [250, 250, 250, 255]
            }
        } else {
            [18, 22, 28, 255]
        }
    });

    for mode in ["saliency", "auto"] {
        let cmd = format!("w=100&h=100&c.focus={mode}&format=png");
        let (w, h, px) = run_command(&png, &cmd, None).unwrap();
        assert_eq!((w, h), (100, 100));
        let m = mean_rgb(&px);
        assert!(
            m[0] > 80.0,
            "c.focus={mode} should lock onto the bright off-center subject instead of dark background, got {m:?}"
        );
    }
}

#[test]
fn faces_mode_and_zoom_and_salientareas_and_finalmode() {
    let png = build_png_rgba(480, 240, |x, y| {
        if (300..420).contains(&x) && (60..180).contains(&y) {
            [240, 200, 50, 255]
        } else {
            [40, 45, 50, 255]
        }
    });

    // c.focus=faces on a non-face image falls back cleanly to auto/saliency.
    let (w, h, _) = run_command(&png, "w=80&h=80&c.focus=faces&format=png", None).unwrap();
    assert_eq!((w, h), (80, 80));

    // c.zoom=true (maximal) vs c.zoom=false (minimal).
    let (zw, zh, zoom_px) =
        run_command(&png, "w=80&h=80&c.focus=65,25,85,75&c.zoom=true&format=png", None).unwrap();
    assert_eq!((zw, zh), (80, 80));
    let (mw, mh, min_px) =
        run_command(&png, "w=80&h=80&c.focus=65,25,85,75&c.zoom=false&format=png", None).unwrap();
    assert_eq!((mw, mh), (80, 80));
    // Zoomed crop should contain more yellow subject relative to dark background.
    assert!(
        mean_rgb(&zoom_px)[0] >= mean_rgb(&min_px)[0],
        "c.zoom=true should frame tighter around focus rect: zoom={:?} min={:?}",
        mean_rgb(&zoom_px),
        mean_rgb(&min_px)
    );

    // c.salientareas weighted 5-tuple + c.finalmode=pad.
    let (sw, sh, _) = run_command(
        &png,
        "w=80&h=80&c.salientareas=62,25,88,75,3.0&c.finalmode=crop&format=png",
        None,
    )
    .unwrap();
    assert_eq!((sw, sh), (80, 80));

    // c.focus=x,y maps to gravity point.
    let (gw, gh, _) =
        run_command(&png, "w=80&h=80&mode=crop&c.focus=80,50&format=png", None).unwrap();
    assert_eq!((gw, gh), (80, 80));
}

#[test]
fn security_denies_smart_crop_monotonically() {
    let png = build_png_rgba(120, 80, |_, _| [100, 150, 200, 255]);

    // Inline deny.
    let mut deny = s::ExecutionSecurity::unspecified();
    deny.allow_smart_crop = Some(false);
    let err = run_command(&png, "w=60&h=60&c.focus=auto&format=png", Some(deny))
        .expect_err("allow_smart_crop=false must reject smart crop");
    assert_eq!(err.kind, ErrorKind::InvalidOperation);
    assert_eq!(err.to_error_details().reason.as_deref(), Some("smart_crop_denied"));

    // Context-level trusted policy cannot be widened by inline job security.
    crate::common::test_init();
    let mut c = Context::create().unwrap();
    let mut trusted = s::ExecutionSecurity::sane_defaults();
    trusted.allow_smart_crop = Some(false);
    c.set_trusted_policy(trusted).unwrap();
    c.add_input_vector(0, png).unwrap();
    c.add_output_buffer(1).unwrap();

    let mut widen = s::ExecutionSecurity::unspecified();
    widen.allow_smart_crop = Some(true);
    let execute = s::Execute001 {
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: Some(widen),
        framewise: s::Framewise::Steps(vec![s::Node::CommandString {
            kind: s::CommandStringKind::ImageResizer4,
            value: "w=60&h=60&c.focus=auto&format=png".to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: None,
        }]),
    };
    let err = c.execute_1(execute).expect_err("inline security must not widen allow_smart_crop");
    assert_eq!(err.kind, ErrorKind::InvalidArgument);
}

#[test]
fn smart_crop_respects_pre_cancellation() {
    crate::common::test_init();
    let png = build_png_rgba(160, 120, |x, y| [(x % 256) as u8, (y % 256) as u8, 80, 255]);
    let tsc = imageflow_core::ThreadSafeContext::create_can_panic().unwrap();
    tsc.request_cancellation();
    let mut c = tsc.context_mut_or_poisoned().unwrap();
    c.add_input_vector(0, png).unwrap();
    c.add_output_buffer(1).unwrap();

    let execute = s::Execute001 {
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        framewise: s::Framewise::Steps(vec![s::Node::CommandString {
            kind: s::CommandStringKind::ImageResizer4,
            value: "w=80&h=80&c.focus=auto&format=png".to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: None,
        }]),
    };
    let err = c.execute_1(execute).expect_err("cancelled context must fail");
    assert_eq!(err.kind, ErrorKind::OperationCancelled);
}
