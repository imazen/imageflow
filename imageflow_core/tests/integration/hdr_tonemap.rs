//! HDR CICP (PQ / HLG) tone-mapping integration tests (imageflow#804).
//!
//! Verifies that 16-bit/10-bit PQ (transfer 16) and HLG (transfer 18) inputs
//! are decoded at native high precision and tone-mapped to SDR sRGB via
//! `zenpixels-convert`'s BT.2446A + OKLch soft gamut compression rather than
//! clipping highlights or pre-quantizing to 8-bit.

use imageflow_core::Context;
use imageflow_types as s;
use std::path::PathBuf;

/// SMPTE ST 2084 (PQ) inverse EOTF: linear nits in `[0, 10000]` → `[0, 1]`.
fn pq_oetf(nits: f64) -> f64 {
    const M1: f64 = 2610.0 / 16384.0;
    const M2: f64 = 2523.0 / 4096.0 * 128.0;
    const C1: f64 = 3424.0 / 4096.0;
    const C2: f64 = 2413.0 / 4096.0 * 32.0;
    const C3: f64 = 2392.0 / 4096.0 * 32.0;
    let y = (nits / 10000.0).clamp(0.0, 1.0);
    let ym1 = y.powf(M1);
    ((C1 + C2 * ym1) / (1.0 + C3 * ym1)).powf(M2)
}

/// ARIB STD-B67 (HLG) OETF: scene-referred `[0, 1]` → `[0, 1]`.
fn hlg_oetf(e: f64) -> f64 {
    const A: f64 = 0.17883277;
    const B: f64 = 0.28466892;
    const C: f64 = 0.55991073;
    let e = e.clamp(0.0, 1.0);
    if e <= 1.0 / 12.0 {
        (3.0 * e).sqrt()
    } else {
        A * (12.0 * e - B).ln() + C
    }
}

/// Build a valid 16-bit RGB PNG with a `cICP` chunk (`[cp, tc, mc, full_range]`).
fn build_16bit_cicp_png(width: u32, height: u32, rgb16: &[[u16; 3]], cicp: [u8; 4]) -> Vec<u8> {
    assert_eq!(rgb16.len(), (width * height) as usize);
    let mut raw = Vec::with_capacity(height as usize * (1 + width as usize * 6));
    for y in 0..height as usize {
        raw.push(0); // filter: None
        for x in 0..width as usize {
            let [r, g, b] = rgb16[y * width as usize + x];
            raw.extend_from_slice(&r.to_be_bytes());
            raw.extend_from_slice(&g.to_be_bytes());
            raw.extend_from_slice(&b.to_be_bytes());
        }
    }

    let mut out = Vec::new();
    out.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);

    let write_chunk = |dst: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]| {
        dst.extend_from_slice(&(data.len() as u32).to_be_bytes());
        dst.extend_from_slice(tag);
        dst.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(4 + data.len());
        crc_input.extend_from_slice(tag);
        crc_input.extend_from_slice(data);
        let crc = crc32_ieee(&crc_input);
        dst.extend_from_slice(&crc.to_be_bytes());
    };

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(16); // bit depth
    ihdr.push(2); // color type RGB
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace
    write_chunk(&mut out, b"IHDR", &ihdr);
    write_chunk(&mut out, b"cICP", &cicp);

    // Uncompressed zlib stream (stored deflate blocks)
    let idat = zlib_stored(&raw);
    write_chunk(&mut out, b"IDAT", &idat);
    write_chunk(&mut out, b"IEND", &[]);
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut z = Vec::with_capacity(data.len() + 32);
    z.push(0x78);
    z.push(0x01);
    let mut offset = 0;
    while offset < data.len() {
        let len = (data.len() - offset).min(65535);
        let is_last = offset + len == data.len();
        z.push(if is_last { 1 } else { 0 });
        z.extend_from_slice(&(len as u16).to_le_bytes());
        z.extend_from_slice(&(!(len as u16)).to_le_bytes());
        z.extend_from_slice(&data[offset..offset + len]);
        offset += len;
    }
    z.extend_from_slice(&adler32(data).to_be_bytes());
    z
}

fn decode_via_imageflow(input_bytes: &[u8], command: &str) -> (u32, u32, Vec<u8>) {
    crate::common::test_init();
    let mut c = Context::create().unwrap();
    c.add_input_vector(0, input_bytes.to_vec()).unwrap();
    c.add_output_buffer(1).unwrap();
    let execute = s::Execute001 {
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        framewise: s::Framewise::Steps(vec![s::Node::CommandString {
            kind: s::CommandStringKind::ImageResizer4,
            value: command.to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: None,
        }]),
    };
    c.execute_1(execute).expect("execute_1 should succeed");
    let out_bytes = c.take_output_buffer(1).unwrap();
    let decoded = crate::common::decode_png_rgba32(&out_bytes);
    let w = decoded.width as u32;
    let h = decoded.height as u32;
    let rgba = decoded.buffer.iter().flat_map(|px| [px.r, px.g, px.b, px.a]).collect();
    (w, h, rgba)
}

#[test]
fn pq_16bit_cicp_png_tone_maps_highlights_monotonically() {
    // 6 neutral stops in Rec.2020 PQ: 50, 100, 203 (diffuse white), 500, 1000, 4000 nits.
    let stops = [50.0, 100.0, 203.0, 500.0, 1000.0, 4000.0];
    let w = 6 * 8;
    let h = 8;
    let mut pixels = Vec::with_capacity((w * h) as usize);
    for _y in 0..h {
        for &nits in &stops {
            let code = (pq_oetf(nits) * 65535.0).round() as u16;
            for _ in 0..8 {
                pixels.push([code, code, code]);
            }
        }
    }
    // cICP: Rec.2020 primaries (9), PQ transfer (16), Identity/RGB (0), full range (1).
    let png = build_16bit_cicp_png(w, h, &pixels, [9, 16, 0, 1]);

    let (ow, oh, sdr) = decode_via_imageflow(&png, "format=png");
    assert_eq!((ow, oh), (w, h));

    let sampled: Vec<u8> = (0..stops.len())
        .map(|i| {
            let x = i * 8 + 4;
            let idx = (4 * ow as usize + x) * 4;
            sdr[idx]
        })
        .collect();

    // Highlights above 203 nits must NOT all clip to 255; BT.2446A must roll them off monotonically.
    for pair in sampled.windows(2) {
        assert!(
            pair[0] < pair[1],
            "PQ tone-mapped ramp must stay strictly monotonic (no highlight clipping): {sampled:?}"
        );
    }
    assert!(
        sampled[2] >= 90 && sampled[2] <= 245,
        "203-nit diffuse white should sit in sensible SDR mid range under 4000-nit peak, got {sampled:?}"
    );
    assert!(
        sampled[3] < 255 && sampled[4] < 255,
        "500-nit and 1000-nit highlights must roll off below 255, got {sampled:?}"
    );

    // Ignoring color profile should bypass tone mapping and yield visibly different values.
    let (_, _, raw) = decode_via_imageflow(&png, "format=png&ignoreicc=true");
    assert_ne!(
        sdr, raw,
        "ignoreicc=true must bypass HDR tone mapping and differ from tone-mapped output"
    );
}

#[test]
fn hlg_16bit_cicp_png_tone_maps_cleanly() {
    let stops = [0.05, 0.15, 0.35, 0.60, 0.85, 1.0];
    let w = 6 * 8;
    let h = 8;
    let mut pixels = Vec::with_capacity((w * h) as usize);
    for _y in 0..h {
        for &scene in &stops {
            let code = (hlg_oetf(scene) * 65535.0).round() as u16;
            for _ in 0..8 {
                pixels.push([code, code, code]);
            }
        }
    }
    // cICP: Rec.2020 primaries (9), HLG transfer (18), RGB (0), full range (1).
    let png = build_16bit_cicp_png(w, h, &pixels, [9, 18, 0, 1]);

    let (ow, oh, sdr) = decode_via_imageflow(&png, "format=png");
    assert_eq!((ow, oh), (w, h));

    let sampled: Vec<u8> = (0..stops.len())
        .map(|i| {
            let x = i * 8 + 4;
            let idx = (4 * ow as usize + x) * 4;
            sdr[idx]
        })
        .collect();

    for pair in sampled.windows(2) {
        assert!(pair[0] < pair[1], "HLG tone-mapped ramp must be strictly monotonic: {sampled:?}");
    }
    assert!(sampled[0] > 0 && sampled[5] > 200, "unexpected HLG range: {sampled:?}");
}

#[test]
fn pq_rec2020_saturated_primaries_gamut_compress_cleanly() {
    // Bright saturated Rec.2020 red, green, blue at 600 nits.
    let hi = (pq_oetf(600.0) * 65535.0).round() as u16;
    let lo = (pq_oetf(10.0) * 65535.0).round() as u16;
    let colors = [[hi, lo, lo], [lo, hi, lo], [lo, lo, hi]];
    let w = 24;
    let h = 8;
    let mut pixels = Vec::with_capacity((w * h) as usize);
    for _ in 0..h {
        for &rgb in &colors {
            for _ in 0..8 {
                pixels.push(rgb);
            }
        }
    }
    let png = build_16bit_cicp_png(w, h, &pixels, [9, 16, 0, 1]);
    let (_, _, sdr) = decode_via_imageflow(&png, "format=png");

    let px = |x: usize| -> [u8; 3] {
        let i = (4 * w as usize + x) * 4;
        [sdr[i], sdr[i + 1], sdr[i + 2]]
    };
    let red = px(4);
    let green = px(12);
    let blue = px(20);
    assert!(red[0] > red[1] && red[0] > red[2], "red dominance lost: {red:?}");
    assert!(green[1] > green[0] && green[1] > green[2], "green dominance lost: {green:?}");
    assert!(blue[2] > blue[0] && blue[2] > blue[1], "blue dominance lost: {blue:?}");
}

fn codec_corpus_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("CODEC_CORPUS_DIR") {
        let p = PathBuf::from(dir);
        if p.is_dir() {
            return Some(p);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let p = PathBuf::from(home).join("work/codec-corpus");
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

#[test]
fn corpus_hdr_avif_and_jxl_tone_map_to_valid_sdr() {
    let Some(corpus) = codec_corpus_dir() else {
        // CI environments without local codec-corpus checkout rely on synthetic PQ/HLG tests above.
        return;
    };

    let fixtures = [
        "avif-conformance/valid/libavif_io_cosmos1650_yuv444_10bpc_p3pq.avif",
        "avif-conformance/valid/netflix_hdr_yuv420_qp10.avif",
        "jxl/features/colorspace_Rec2100PQ.jxl",
        "jxl/features/colorspace_Rec2100HLG.jxl",
        "jxl/features/intensity_target_1000nits.jxl",
    ];

    for rel in fixtures {
        let path = corpus.join(rel);
        assert!(path.exists(), "missing expected codec-corpus HDR fixture: {}", path.display());
        let bytes = std::fs::read(&path).unwrap();
        let (w, h, sdr) = decode_via_imageflow(&bytes, "w=128&mode=max&format=png");
        assert!(w > 0 && h > 0, "{rel}: empty output");
        assert_eq!(sdr.len(), (w * h * 4) as usize);

        let mut min_luma = 255u8;
        let mut max_luma = 0u8;
        let mut sum_luma = 0u64;
        for px in sdr.as_chunks::<4>().0 {
            let l = ((u32::from(px[0]) * 54 + u32::from(px[1]) * 183 + u32::from(px[2]) * 19) >> 8)
                as u8;
            min_luma = min_luma.min(l);
            max_luma = max_luma.max(l);
            sum_luma += u64::from(l);
        }
        let mean_luma = sum_luma as f64 / (w as f64 * h as f64);
        assert!(
            max_luma > min_luma && mean_luma > 5.0 && mean_luma < 250.0,
            "{rel}: degenerate tone-mapped SDR histogram min={min_luma} max={max_luma} mean={mean_luma:.1}"
        );
    }
}
