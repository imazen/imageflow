//! Integration tests for opt-in Pure safe-Rust extra decode formats
//! (`tiff`, `ico`, `raw`).
//!
//! Covers:
//! - Default-off behavior (`format_unsupported` when features are disabled)
//! - Single-page & multi-page TIFF + BigTIFF + `codec_restrictions` (`tiff`)
//! - Multi-entry ICO (PNG + 32/24/8-bpp DIB + 1-bpp AND mask) via `zenbitmaps` (`ico`)
//! - DNG & Camera RAW (CR2, NEF, ARW, ORF, RW2, etc.) + per-format restrictions (`raw`)
//! - Two-tier TIFF/DNG/RAW sniffing coexistence & `v1/capabilities`

use imageflow_core::{Context, ErrorKind};
use imageflow_types as s;
use std::path::PathBuf;

#[allow(dead_code)]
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

/// Build an uncompressed little-endian classic TIFF with 1 or more RGB/RGBA pages.
#[allow(dead_code)]
fn build_uncompressed_tiff(pages: &[(u32, u32, bool, Vec<u8>)]) -> Vec<u8> {
    assert!(!pages.is_empty());
    let mut out = Vec::new();
    // Classic TIFF LE header: "II", 42, first IFD offset = 8.
    out.extend_from_slice(&[b'I', b'I', 42, 0]);
    out.extend_from_slice(&8u32.to_le_bytes());

    for (idx, (w, h, has_alpha, pixels)) in pages.iter().enumerate() {
        let spp: u16 = if *has_alpha { 4 } else { 3 };
        assert_eq!(pixels.len(), (*w as usize) * (*h as usize) * (spp as usize));
        let tag_count: u16 = if *has_alpha { 10 } else { 9 };
        let ifd_start = out.len();
        let ifd_size = 2 + (tag_count as usize) * 12 + 4;
        let bps_offset = (ifd_start + ifd_size) as u32;
        let bps_bytes = (spp as usize) * 2;
        let strip_offset = (ifd_start + ifd_size + bps_bytes) as u32;
        let next_ifd_offset = if idx + 1 < pages.len() {
            let mut next = (strip_offset as usize) + pixels.len();
            if next % 2 != 0 {
                next += 1;
            }
            next as u32
        } else {
            0u32
        };

        let write_entry = |buf: &mut Vec<u8>, tag: u16, ty: u16, count: u32, val: u32| {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&ty.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());
            buf.extend_from_slice(&val.to_le_bytes());
        };

        out.extend_from_slice(&tag_count.to_le_bytes());
        write_entry(&mut out, 256, 4, 1, *w); // ImageWidth
        write_entry(&mut out, 257, 4, 1, *h); // ImageLength
        write_entry(&mut out, 258, 3, u32::from(spp), bps_offset); // BitsPerSample
        write_entry(&mut out, 259, 3, 1, 1); // Compression = None
        write_entry(&mut out, 262, 3, 1, 2); // Photometric = RGB
        write_entry(&mut out, 273, 4, 1, strip_offset); // StripOffsets
        write_entry(&mut out, 277, 3, 1, u32::from(spp)); // SamplesPerPixel
        write_entry(&mut out, 278, 4, 1, *h); // RowsPerStrip
        write_entry(&mut out, 279, 4, 1, pixels.len() as u32); // StripByteCounts
        if *has_alpha {
            write_entry(&mut out, 338, 3, 1, 2); // ExtraSamples = Unassociated alpha
        }
        out.extend_from_slice(&next_ifd_offset.to_le_bytes());

        for _ in 0..spp {
            out.extend_from_slice(&8u16.to_le_bytes());
        }
        out.extend_from_slice(pixels);
        if idx + 1 < pages.len() && out.len() % 2 != 0 {
            out.push(0);
        }
    }
    out
}

/// Build an ICO (`image_type = 1`) or CUR (`image_type = 2`) container.
#[allow(dead_code)]
fn build_ico_container(image_type: u16, entries: &[(u32, u32, u16, Vec<u8>)]) -> Vec<u8> {
    let count = entries.len() as u16;
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&image_type.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6usize + entries.len() * 16;
    for (w, h, bpp, payload) in entries {
        out.push(if *w >= 256 { 0 } else { *w as u8 });
        out.push(if *h >= 256 { 0 } else { *h as u8 });
        out.push(0); // color count
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes / hotspot x
        out.extend_from_slice(&bpp.to_le_bytes()); // bpp / hotspot y
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += payload.len();
    }
    for (_, _, _, payload) in entries {
        out.extend_from_slice(payload);
    }
    out
}

/// Pack a top-down boolean transparency mask (`true` = transparent) into a
/// bottom-up 1-bpp ICO AND mask padded to 4-byte rows.
#[allow(dead_code)]
fn encode_and_mask_bottom_up(w: u32, h: u32, transparent_top_down: &[bool]) -> Vec<u8> {
    assert_eq!(transparent_top_down.len(), (w * h) as usize);
    let row_bytes = (w as usize).div_ceil(32) * 4;
    let mut out = vec![0u8; row_bytes * (h as usize)];
    for y in 0..h as usize {
        let mask_row = (h as usize - 1) - y;
        for x in 0..w as usize {
            if transparent_top_down[y * w as usize + x] {
                out[mask_row * row_bytes + (x >> 3)] |= 0x80 >> (x & 7);
            }
        }
    }
    out
}

#[allow(dead_code)]
fn build_dib_32bpp(
    w: u32,
    h: u32,
    rgba_top_down: &[[u8; 4]],
    and_transparent_top_down: Option<&[bool]>,
) -> Vec<u8> {
    assert_eq!(rgba_top_down.len(), (w * h) as usize);
    let mut dib = Vec::new();
    dib.extend_from_slice(&40u32.to_le_bytes()); // biSize
    dib.extend_from_slice(&(w as i32).to_le_bytes()); // biWidth
    dib.extend_from_slice(&((h * 2) as i32).to_le_bytes()); // biHeight = 2*h
    dib.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    dib.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    dib.extend_from_slice(&0u32.to_le_bytes()); // biSizeImage
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    // Bottom-up BGRA XOR bitmap
    for y in (0..h as usize).rev() {
        for x in 0..w as usize {
            let [r, g, b, a] = rgba_top_down[y * w as usize + x];
            dib.extend_from_slice(&[b, g, r, a]);
        }
    }
    let mask = match and_transparent_top_down {
        Some(m) => encode_and_mask_bottom_up(w, h, m),
        None => encode_and_mask_bottom_up(w, h, &vec![false; (w * h) as usize]),
    };
    dib.extend_from_slice(&mask);
    dib
}

#[allow(dead_code)]
fn build_dib_24bpp(
    w: u32,
    h: u32,
    rgb_top_down: &[[u8; 3]],
    and_transparent_top_down: &[bool],
) -> Vec<u8> {
    assert_eq!(rgb_top_down.len(), (w * h) as usize);
    let xor_row_bytes = (((w as usize) * 3) + 3) & !3;
    let mut dib = Vec::new();
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(w as i32).to_le_bytes());
    dib.extend_from_slice(&((h * 2) as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&24u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..h as usize).rev() {
        let row_start = dib.len();
        for x in 0..w as usize {
            let [r, g, b] = rgb_top_down[y * w as usize + x];
            dib.extend_from_slice(&[b, g, r]);
        }
        dib.resize(row_start + xor_row_bytes, 0);
    }
    dib.extend_from_slice(&encode_and_mask_bottom_up(w, h, and_transparent_top_down));
    dib
}

#[allow(dead_code)]
fn build_dib_8bpp_paletted(
    w: u32,
    h: u32,
    palette_rgb: &[[u8; 3]],
    indices_top_down: &[u8],
    and_transparent_top_down: &[bool],
) -> Vec<u8> {
    assert_eq!(indices_top_down.len(), (w * h) as usize);
    let xor_row_bytes = (w as usize + 3) & !3;
    let mut dib = Vec::new();
    dib.extend_from_slice(&40u32.to_le_bytes());
    dib.extend_from_slice(&(w as i32).to_le_bytes());
    dib.extend_from_slice(&((h * 2) as i32).to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&8u16.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&0i32.to_le_bytes());
    dib.extend_from_slice(&(palette_rgb.len() as u32).to_le_bytes());
    dib.extend_from_slice(&0u32.to_le_bytes());
    for &[r, g, b] in palette_rgb {
        dib.extend_from_slice(&[b, g, r, 0]);
    }
    for y in (0..h as usize).rev() {
        let row_start = dib.len();
        for x in 0..w as usize {
            dib.push(indices_top_down[y * w as usize + x]);
        }
        dib.resize(row_start + xor_row_bytes, 0);
    }
    dib.extend_from_slice(&encode_and_mask_bottom_up(w, h, and_transparent_top_down));
    dib
}

#[allow(dead_code)]
fn decode_to_png_rgba(
    input: &[u8],
    command: Option<s::DecoderCommand>,
    query: Option<&str>,
) -> Result<(u32, u32, Vec<u8>), imageflow_core::FlowError> {
    let mut ctx = Context::create()?;
    ctx.add_input_vector(0, input.to_vec())?;
    ctx.add_output_buffer(1)?;
    if let Some(cmd) = command {
        ctx.tell_decoder(0, cmd)?;
    }
    let steps = if let Some(q) = query {
        vec![s::Node::CommandString {
            kind: s::CommandStringKind::ImageResizer4,
            value: q.to_owned(),
            decode: Some(0),
            encode: Some(1),
            watermarks: None,
        }]
    } else {
        vec![
            s::Node::Decode { io_id: 0, commands: None },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: Some(false) },
            },
        ]
    };
    let execute = s::Execute001 {
        job_options: None,
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        framewise: s::Framewise::Steps(steps),
    };
    ctx.execute_1(execute)?;
    let png = ctx.take_output_buffer(1)?;
    let decoded = crate::common::decode_png_rgba32(&png);
    let w = decoded.width as u32;
    let h = decoded.height as u32;
    let rgba = decoded.buffer.iter().flat_map(|px| [px.r, px.g, px.b, px.a]).collect();
    Ok((w, h, rgba))
}

// ---------------------------------------------------------------------------
// 1. Default-off tests (confirm all three formats stay opt-in)
// ---------------------------------------------------------------------------

#[cfg(not(feature = "tiff"))]
#[test]
fn tiff_and_bigtiff_are_opt_in_and_report_format_unsupported_by_default() {
    let tiff = build_uncompressed_tiff(&[(4, 4, false, vec![128; 4 * 4 * 3])]);
    let bigtiff = [b'I', b'I', 43, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    for (label, bytes) in [("tiff", &tiff[..]), ("bigtiff", &bigtiff[..])] {
        let mut ctx = Context::create().unwrap();
        ctx.add_copied_input_buffer(0, bytes).unwrap();
        let (resp, res) = ctx.message("v1/get_image_info", br#"{"io_id": 0}"#);
        assert!(res.is_err(), "{label} should be rejected without `tiff` feature");
        assert_eq!(res.unwrap_err().kind, ErrorKind::NoEnabledDecoderFound);
        let val: serde_json::Value = serde_json::from_slice(&resp.response_json).unwrap();
        assert_eq!(val["error_details"]["reason"], "format_unsupported");
        assert_eq!(val["error_details"]["format"], "tiff");
    }

    let caps_resp =
        imageflow_core::json::try_invoke_static("v1/capabilities", b"{}").unwrap().unwrap();
    let val: serde_json::Value = serde_json::from_slice(&caps_resp.response_json).unwrap();
    assert!(val["data"]["formats"].get("tiff").is_none());
}

#[cfg(not(feature = "ico"))]
#[test]
fn ico_is_opt_in_and_reports_format_unsupported_by_default() {
    let dib = build_dib_32bpp(4, 4, &[[255, 0, 0, 255]; 16], None);
    let ico = build_ico_container(1, &[(4, 4, 32, dib)]);

    let mut ctx = Context::create().unwrap();
    ctx.add_copied_input_buffer(0, &ico).unwrap();
    let (resp, res) = ctx.message("v1/get_image_info", br#"{"io_id": 0}"#);
    assert!(res.is_err());
    assert_eq!(res.unwrap_err().kind, ErrorKind::NoEnabledDecoderFound);
    let val: serde_json::Value = serde_json::from_slice(&resp.response_json).unwrap();
    assert_eq!(val["error_details"]["reason"], "format_unsupported");
    assert_eq!(val["error_details"]["format"], "ico");

    let caps_resp =
        imageflow_core::json::try_invoke_static("v1/capabilities", b"{}").unwrap().unwrap();
    let val: serde_json::Value = serde_json::from_slice(&caps_resp.response_json).unwrap();
    assert!(val["data"]["formats"].get("ico").is_none());
}

#[cfg(not(feature = "raw"))]
#[test]
fn raw_is_opt_in_and_reports_format_unsupported_by_default() {
    // Olympus ORF magic ("IIRO") is unconditionally recognized as `raw`.
    let orf = [b'I', b'I', 0x52, 0x4F, 0x08, 0x00, 0x00, 0x00];
    let mut ctx = Context::create().unwrap();
    ctx.add_copied_input_buffer(0, &orf).unwrap();
    let (resp, res) = ctx.message("v1/get_image_info", br#"{"io_id": 0}"#);
    assert!(res.is_err());
    assert_eq!(res.unwrap_err().kind, ErrorKind::NoEnabledDecoderFound);
    let val: serde_json::Value = serde_json::from_slice(&resp.response_json).unwrap();
    assert_eq!(val["error_details"]["reason"], "format_unsupported");
    assert_eq!(val["error_details"]["format"], "raw");

    let caps_resp =
        imageflow_core::json::try_invoke_static("v1/capabilities", b"{}").unwrap().unwrap();
    let val: serde_json::Value = serde_json::from_slice(&caps_resp.response_json).unwrap();
    assert!(val["data"]["formats"].get("raw").is_none());
    assert!(val["data"]["formats"].get("dng").is_none());
}

// ---------------------------------------------------------------------------
// 2. TIFF tests (`feature = "tiff"`)
// ---------------------------------------------------------------------------

#[cfg(feature = "tiff")]
mod tiff_tests {
    use super::*;

    #[test]
    fn tiff_decodes_synthetic_rgb_and_rgba_and_resizes() {
        let mut rgb = Vec::with_capacity(8 * 6 * 3);
        for _ in 0..(8 * 6) {
            rgb.extend_from_slice(&[200, 60, 40]);
        }
        let tiff_rgb = build_uncompressed_tiff(&[(8, 6, false, rgb)]);
        let (w, h, rgba) = decode_to_png_rgba(&tiff_rgb, None, None).unwrap();
        assert_eq!((w, h), (8, 6));
        assert_eq!(&rgba[..4], &[200, 60, 40, 255]);

        let mut rgba_px = Vec::with_capacity(8 * 8 * 4);
        for y in 0..8 {
            for _x in 0..8 {
                let a = if y < 4 { 0 } else { 255 };
                rgba_px.extend_from_slice(&[10, 180, 90, a]);
            }
        }
        let tiff_rgba = build_uncompressed_tiff(&[(8, 8, true, rgba_px)]);
        let (w2, h2, out2) = decode_to_png_rgba(&tiff_rgba, None, None).unwrap();
        assert_eq!((w2, h2), (8, 8));
        assert_eq!(out2[3], 0, "top half must preserve transparent alpha");
        let bot_idx = (5 * 8 + 4) * 4;
        assert_eq!(&out2[bot_idx..bot_idx + 4], &[10, 180, 90, 255]);

        // Resize via RIAPI querystring.
        let (rw, rh, _) =
            decode_to_png_rgba(&tiff_rgb, None, Some("w=4&h=3&mode=stretch&format=png")).unwrap();
        assert_eq!((rw, rh), (4, 3));
    }

    #[test]
    fn tiff_multipage_select_frame_and_out_of_range() {
        // Page 0: 6x4 solid red; Page 1: 10x8 solid blue.
        let p0 = [220u8, 20, 20].repeat(6 * 4);
        let p1 = [20u8, 40, 230].repeat(10 * 8);
        let tiff = build_uncompressed_tiff(&[(6, 4, false, p0), (10, 8, false, p1)]);

        // Default -> page 0
        let (w0, h0, px0) = decode_to_png_rgba(&tiff, None, None).unwrap();
        assert_eq!((w0, h0), (6, 4));
        assert_eq!(&px0[..4], &[220, 20, 20, 255]);

        // SelectFrame(0) -> page 0
        let (wf0, hf0, pxf0) =
            decode_to_png_rgba(&tiff, Some(s::DecoderCommand::SelectFrame(0)), None).unwrap();
        assert_eq!((wf0, hf0), (6, 4));
        assert_eq!(&pxf0[..4], &[220, 20, 20, 255]);

        // SelectFrame(1) -> page 1 (different dimensions + blue pixels)
        let (wf1, hf1, pxf1) =
            decode_to_png_rgba(&tiff, Some(s::DecoderCommand::SelectFrame(1)), None).unwrap();
        assert_eq!((wf1, hf1), (10, 8));
        assert_eq!(&pxf1[..4], &[20, 40, 230, 255]);

        // SelectFrame(99) -> InvalidArgument
        let err = decode_to_png_rgba(&tiff, Some(s::DecoderCommand::SelectFrame(99)), None)
            .expect_err("out-of-range TIFF page must fail");
        assert_eq!(err.kind, ErrorKind::InvalidArgument);
    }

    #[test]
    fn tiff_codec_restrictions_deny_format_and_codec() {
        let tiff = build_uncompressed_tiff(&[(4, 4, false, vec![90; 4 * 4 * 3])]);
        let mut ctx = Context::create().unwrap();
        ctx.add_copied_input_buffer(0, &tiff).unwrap();

        let deny_fmt = serde_json::json!({
            "io_id": 0,
            "security": { "codec_restrictions": { "decode_formats": { "deny": ["tiff"] } } }
        });
        let (r1, res1) = ctx.message("v1/get_image_info", deny_fmt.to_string().as_bytes());
        assert!(res1.is_err());
        let v1: serde_json::Value = serde_json::from_slice(&r1.response_json).unwrap();
        assert_eq!(v1["error_details"]["reason"], "format_denied");
        assert_eq!(v1["error_details"]["format"], "tiff");

        let deny_codec = serde_json::json!({
            "io_id": 0,
            "security": { "codec_restrictions": { "decoders": { "deny": ["zentiff"] } } }
        });
        let (r2, res2) = ctx.message("v1/get_image_info", deny_codec.to_string().as_bytes());
        assert!(res2.is_err());
        let v2: serde_json::Value = serde_json::from_slice(&r2.response_json).unwrap();
        assert_eq!(v2["error_details"]["reason"], "codec_denied");
        assert_eq!(v2["error_details"]["format"], "tiff");
    }

    #[test]
    fn tiff_corpus_lzw_bigtiff_12bit_and_two_ifds() {
        let Some(corpus) = codec_corpus_dir() else {
            return;
        };

        let fixtures = [
            "tiff-conformance/valid/kodim02-lzw.tif",
            "tiff-conformance/valid/32bpp-None.tiff",
            "tiff-conformance/valid/BigTIFF.tif",
            "tiff-conformance/valid/BigTIFFMotorola.tif",
            "tiff-conformance/valid/12bit.cropped.rgb.tiff",
        ];
        for rel in fixtures {
            let path = corpus.join(rel);
            assert!(path.exists(), "missing expected corpus TIFF fixture: {}", path.display());
            let bytes = std::fs::read(&path).unwrap();
            let (w, h, rgba) = decode_to_png_rgba(&bytes, None, Some("w=64&mode=max&format=png"))
                .unwrap_or_else(|e| panic!("failed decoding {rel}: {e}"));
            assert!(w > 0 && h > 0 && rgba.len() == (w * h * 4) as usize, "{rel}: bad dims");
        }

        // Multi-page corpus fixture: decode both IFD 0 and IFD 1.
        let multi_path = corpus.join("tiff-conformance/edge-cases/test_two_ifds.tif");
        assert!(
            multi_path.exists(),
            "missing expected multi-IFD TIFF fixture: {}",
            multi_path.display()
        );
        let multi_bytes = std::fs::read(&multi_path).unwrap();
        let (w0, h0, _) =
            decode_to_png_rgba(&multi_bytes, Some(s::DecoderCommand::SelectFrame(0)), None)
                .expect("two_ifds page 0");
        let (w1, h1, _) =
            decode_to_png_rgba(&multi_bytes, Some(s::DecoderCommand::SelectFrame(1)), None)
                .expect("two_ifds page 1");
        assert!(w0 > 0 && h0 > 0 && w1 > 0 && h1 > 0);
        let err = decode_to_png_rgba(&multi_bytes, Some(s::DecoderCommand::SelectFrame(5)), None)
            .expect_err("two_ifds page 5 should be out of range");
        assert_eq!(err.kind, ErrorKind::InvalidArgument);
    }
}

// ---------------------------------------------------------------------------
// 3. ICO tests (`feature = "ico"`, via `zenbitmaps`)
// ---------------------------------------------------------------------------

#[cfg(feature = "ico")]
mod ico_tests {
    use super::*;

    #[test]
    fn ico_multi_entry_selects_largest_by_default_and_honors_select_frame() {
        // Entry 0: 16x16 32-bit ARGB DIB (solid red)
        let dib16 = build_dib_32bpp(16, 16, &[[230, 30, 30, 255]; 16 * 16], None);
        // Entry 1: 32x32 PNG (solid green with half-alpha top row)
        let mut png32_rgba = vec![0u8; 32 * 32 * 4];
        for y in 0..32 {
            for x in 0..32 {
                let i = (y * 32 + x) * 4;
                png32_rgba[i..i + 4].copy_from_slice(&[20, 200, 40, if y == 0 { 0 } else { 255 }]);
            }
        }
        let png32 = zenpng::encode_rgba8(32, 32, &png32_rgba).unwrap().into_vec();

        let ico = build_ico_container(1, &[(16, 16, 32, dib16), (32, 32, 32, png32)]);

        // Default selects largest (32x32 PNG)
        let (w, h, rgba) = decode_to_png_rgba(&ico, None, None).unwrap();
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba[3], 0, "top row alpha should be 0");
        let mid = (16 * 32 + 16) * 4;
        assert_eq!(&rgba[mid..mid + 4], &[20, 200, 40, 255]);

        // SelectFrame(0) selects 16x16 DIB
        let (w0, h0, rgba0) =
            decode_to_png_rgba(&ico, Some(s::DecoderCommand::SelectFrame(0)), None).unwrap();
        assert_eq!((w0, h0), (16, 16));
        assert_eq!(&rgba0[..4], &[230, 30, 30, 255]);

        // SelectFrame(1) selects 32x32 PNG
        let (w1, h1, _) =
            decode_to_png_rgba(&ico, Some(s::DecoderCommand::SelectFrame(1)), None).unwrap();
        assert_eq!((w1, h1), (32, 32));

        // SelectFrame(99) -> InvalidArgument
        let err = decode_to_png_rgba(&ico, Some(s::DecoderCommand::SelectFrame(99)), None)
            .expect_err("out-of-range ICO frame must fail");
        assert_eq!(err.kind, ErrorKind::InvalidArgument);
    }

    #[test]
    fn ico_dib_24bpp_8bpp_and_legacy32_apply_and_mask() {
        // 1. 24-bit DIB (4x4): left half transparent via AND mask, right half opaque blue.
        let rgb = [[10, 40, 220]; 16];
        let mut mask = vec![false; 16];
        for y in 0..4 {
            mask[y * 4] = true;
            mask[y * 4 + 1] = true;
        }
        let ico24 = build_ico_container(1, &[(4, 4, 24, build_dib_24bpp(4, 4, &rgb, &mask))]);
        let (w, h, out) = decode_to_png_rgba(&ico24, None, None).unwrap();
        assert_eq!((w, h), (4, 4));
        assert_eq!(out[3], 0, "masked pixel (0,0) must be transparent");
        assert_eq!(&out[8..12], &[10, 40, 220, 255], "unmasked pixel (2,0) must be opaque blue");

        // 2. 8-bit paletted DIB (4x4) with 2 colors + AND mask on pixel (0,0).
        let palette = [[250, 10, 10], [10, 250, 10]];
        let indices = [0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1];
        let mut mask8 = vec![false; 16];
        mask8[0] = true;
        let ico8 = build_ico_container(
            1,
            &[(4, 4, 8, build_dib_8bpp_paletted(4, 4, &palette, &indices, &mask8))],
        );
        let (w8, h8, out8) = decode_to_png_rgba(&ico8, None, None).unwrap();
        assert_eq!((w8, h8), (4, 4));
        assert_eq!(out8[3], 0, "8bpp masked pixel (0,0) must be transparent");
        assert_eq!(&out8[4..8], &[10, 250, 10, 255], "8bpp pixel (1,0) must be opaque green");

        // 3. Legacy 32-bit DIB with all-zero XOR alpha bytes -> falls back to AND mask!
        let mut mask32 = vec![false; 16];
        mask32[0] = true;
        let dib_legacy32 = build_dib_32bpp(4, 4, &[[80, 90, 200, 0]; 16], Some(&mask32));
        let ico_legacy32 = build_ico_container(1, &[(4, 4, 32, dib_legacy32)]);
        let (_, _, out32) = decode_to_png_rgba(&ico_legacy32, None, None).unwrap();
        assert_eq!(out32[3], 0, "legacy 32bpp masked pixel must stay transparent");
        assert_eq!(
            &out32[4..8],
            &[80, 90, 200, 255],
            "legacy 32bpp unmasked pixel must become opaque"
        );
    }

    #[test]
    fn ico_codec_restrictions_deny_format_and_codec() {
        let dib = build_dib_32bpp(4, 4, &[[200, 100, 50, 255]; 16], None);
        let ico = build_ico_container(1, &[(4, 4, 32, dib)]);
        let mut ctx = Context::create().unwrap();
        ctx.add_copied_input_buffer(0, &ico).unwrap();

        let deny_fmt = serde_json::json!({
            "io_id": 0,
            "security": { "codec_restrictions": { "decode_formats": { "deny": ["ico"] } } }
        });
        let (r1, res1) = ctx.message("v1/get_image_info", deny_fmt.to_string().as_bytes());
        assert!(res1.is_err());
        let v1: serde_json::Value = serde_json::from_slice(&r1.response_json).unwrap();
        assert_eq!(v1["error_details"]["reason"], "format_denied");
        assert_eq!(v1["error_details"]["format"], "ico");

        let deny_codec = serde_json::json!({
            "io_id": 0,
            "security": { "codec_restrictions": { "decoders": { "deny": ["zenbitmaps"] } } }
        });
        let (r2, res2) = ctx.message("v1/get_image_info", deny_codec.to_string().as_bytes());
        assert!(res2.is_err());
        let v2: serde_json::Value = serde_json::from_slice(&r2.response_json).unwrap();
        assert_eq!(v2["error_details"]["reason"], "codec_denied");
        assert_eq!(v2["error_details"]["format"], "ico");
    }
}

// ---------------------------------------------------------------------------
// 4. DNG / Camera RAW tests (`feature = "raw"`)
// ---------------------------------------------------------------------------

#[cfg(feature = "raw")]
mod raw_tests {
    use super::*;

    #[test]
    fn raw_and_dng_corpus_decode_and_resize() {
        let Some(corpus) = codec_corpus_dir() else {
            return;
        };

        let fixtures = [
            "raw-conformance/valid/bayer/iphone12pro.dng",
            "raw-conformance/valid/bayer/canon_350d.cr2",
            "raw-conformance/valid/bayer/nikon_d40.nef",
            "raw-conformance/valid/bayer/sony_nex3.arw",
            "raw-conformance/valid/proprietary/olympus_c5050z.orf",
            "raw-conformance/valid/proprietary/panasonic_gf1.rw2",
        ];

        for rel in fixtures {
            let path = corpus.join(rel);
            assert!(path.exists(), "missing expected corpus RAW/DNG fixture: {}", path.display());
            let bytes = std::fs::read(&path).unwrap();
            let (w, h, rgba) = decode_to_png_rgba(&bytes, None, Some("w=96&mode=max&format=png"))
                .unwrap_or_else(|e| panic!("failed decoding {rel}: {e}"));
            assert!(w > 0 && h > 0 && rgba.len() == (w * h * 4) as usize, "{rel}: bad dims");
            let has_nonblack =
                rgba.as_chunks::<4>().0.iter().any(|p| p[0] > 5 || p[1] > 5 || p[2] > 5);
            assert!(has_nonblack, "{rel}: developed RAW output is entirely black");
        }

        // Canon CR3 is explicitly unsupported by zenraw 0.4 and must fail cleanly without panicking.
        let cr3_path = corpus.join("raw-conformance/valid/proprietary/canon_eosr_craw.cr3");
        assert!(cr3_path.exists(), "missing expected CR3 fixture: {}", cr3_path.display());
        let cr3_bytes = std::fs::read(&cr3_path).unwrap();
        let err = decode_to_png_rgba(&cr3_bytes, None, Some("w=96&mode=max&format=png"))
            .expect_err("CR3 is unsupported by zenraw 0.4");
        assert_eq!(err.kind, ErrorKind::ImageDecodingError);
    }

    #[test]
    fn raw_and_dng_codec_restrictions_isolate_formats_and_codec() {
        let Some(corpus) = codec_corpus_dir() else {
            return;
        };
        let dng_path = corpus.join("raw-conformance/valid/bayer/iphone12pro.dng");
        let cr2_path = corpus.join("raw-conformance/valid/bayer/canon_350d.cr2");
        assert!(dng_path.exists() && cr2_path.exists());
        let dng_bytes = std::fs::read(&dng_path).unwrap();
        let cr2_bytes = std::fs::read(&cr2_path).unwrap();

        let mut ctx = Context::create().unwrap();
        ctx.add_input_vector(0, dng_bytes).unwrap();
        ctx.add_input_vector(1, cr2_bytes).unwrap();

        // Deny "raw": CR2 rejected as format_denied, DNG still succeeds!
        let deny_raw = |io_id: i32| {
            serde_json::json!({
                "io_id": io_id,
                "security": { "codec_restrictions": { "decode_formats": { "deny": ["raw"] } } }
            })
        };
        let (_, res_dng) = ctx.message("v1/get_image_info", deny_raw(0).to_string().as_bytes());
        assert!(res_dng.is_ok(), "DNG must remain allowed when only `raw` is denied: {res_dng:?}");
        let (r_cr2, res_cr2) = ctx.message("v1/get_image_info", deny_raw(1).to_string().as_bytes());
        assert!(res_cr2.is_err());
        let v_cr2: serde_json::Value = serde_json::from_slice(&r_cr2.response_json).unwrap();
        assert_eq!(v_cr2["error_details"]["reason"], "format_denied");
        assert_eq!(v_cr2["error_details"]["format"], "raw");

        // Deny "dng": DNG rejected as format_denied, CR2 still succeeds!
        let deny_dng = |io_id: i32| {
            serde_json::json!({
                "io_id": io_id,
                "security": { "codec_restrictions": { "decode_formats": { "deny": ["dng"] } } }
            })
        };
        let (r_dng2, res_dng2) =
            ctx.message("v1/get_image_info", deny_dng(0).to_string().as_bytes());
        assert!(res_dng2.is_err());
        let v_dng2: serde_json::Value = serde_json::from_slice(&r_dng2.response_json).unwrap();
        assert_eq!(v_dng2["error_details"]["reason"], "format_denied");
        assert_eq!(v_dng2["error_details"]["format"], "dng");
        let (_, res_cr2_ok) = ctx.message("v1/get_image_info", deny_dng(1).to_string().as_bytes());
        assert!(res_cr2_ok.is_ok(), "CR2 must remain allowed when only `dng` is denied");

        // Deny "zenraw": both DNG and CR2 fail with codec_denied.
        for (io_id, expected_fmt) in [(0, "dng"), (1, "raw")] {
            let deny_codec = serde_json::json!({
                "io_id": io_id,
                "security": { "codec_restrictions": { "decoders": { "deny": ["zenraw"] } } }
            });
            let (rc, resc) = ctx.message("v1/get_image_info", deny_codec.to_string().as_bytes());
            assert!(resc.is_err());
            let vc: serde_json::Value = serde_json::from_slice(&rc.response_json).unwrap();
            assert_eq!(vc["error_details"]["reason"], "codec_denied");
            assert_eq!(vc["error_details"]["format"], expected_fmt);
        }
    }
}

// ---------------------------------------------------------------------------
// 5. Coexistence & v1/capabilities (`tiff` + `raw`, plus `ico`)
// ---------------------------------------------------------------------------

#[cfg(all(feature = "tiff", feature = "raw"))]
#[test]
fn tiff_dng_raw_coexist_with_two_tier_sniffing_and_capabilities() {
    let plain_tiff = build_uncompressed_tiff(&[(4, 4, false, vec![42; 4 * 4 * 3])]);

    // Crafted minimal DNG (IFD0 has DNGVersion tag 0xC612) and TIFF-RAW (SubIFDs 0x014A).
    let make_ifd0 = |tags: &[u16]| {
        let mut buf = vec![0u8; 8 + 2 + tags.len() * 12 + 4];
        buf[0..4].copy_from_slice(&[b'I', b'I', 42, 0]);
        buf[4..8].copy_from_slice(&8u32.to_le_bytes());
        buf[8..10].copy_from_slice(&(tags.len() as u16).to_le_bytes());
        for (i, &tag) in tags.iter().enumerate() {
            let e = 10 + i * 12;
            buf[e..e + 2].copy_from_slice(&tag.to_le_bytes());
        }
        buf
    };
    let dng_hdr = make_ifd0(&[0x0100, 0x014A, 0xC612]);
    let raw_hdr = make_ifd0(&[0x0100, 0x014A]);

    // Under a single Context, denying each format proves two-tier sniffing routes
    // plain TIFF -> "tiff", DNG -> "dng", and SubIFD TIFF-RAW -> "raw".
    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, plain_tiff).unwrap();
    ctx.add_input_vector(1, dng_hdr).unwrap();
    ctx.add_input_vector(2, raw_hdr).unwrap();

    for (io_id, expected_fmt) in [(0, "tiff"), (1, "dng"), (2, "raw")] {
        let deny = serde_json::json!({
            "io_id": io_id,
            "security": { "codec_restrictions": { "decode_formats": { "deny": [expected_fmt] } } }
        });
        let (resp, res) = ctx.message("v1/get_image_info", deny.to_string().as_bytes());
        assert!(res.is_err(), "io_id={io_id} expected format {expected_fmt} to be denied");
        let v: serde_json::Value = serde_json::from_slice(&resp.response_json).unwrap();
        assert_eq!(v["error_details"]["reason"], "format_denied");
        assert_eq!(v["error_details"]["format"], expected_fmt);
    }

    // Static v1/capabilities lists tiff, dng, raw (and ico when compiled) as decode-only.
    let caps_resp =
        imageflow_core::json::try_invoke_static("v1/capabilities", b"{}").unwrap().unwrap();
    assert!(caps_resp.status_2xx());
    let val: serde_json::Value = serde_json::from_slice(&caps_resp.response_json).unwrap();
    let formats = &val["data"]["formats"];
    let cap_codecs = &val["data"]["codecs"];

    for (fmt, expected_codec) in [("tiff", "zentiff"), ("dng", "zenraw"), ("raw", "zenraw")] {
        assert_eq!(formats[fmt]["can_decode"], true, "{fmt} can_decode");
        assert_eq!(formats[fmt]["can_encode"], false, "{fmt} can_encode");
        assert!(
            formats[fmt]["decoders"].as_array().unwrap().iter().any(|d| d == expected_codec),
            "{fmt} missing decoder {expected_codec}"
        );
        assert!(cap_codecs.get(expected_codec).is_some(), "missing codec {expected_codec}");
    }

    #[cfg(feature = "ico")]
    {
        assert_eq!(formats["ico"]["can_decode"], true);
        assert_eq!(formats["ico"]["can_encode"], false);
        assert_eq!(formats["ico"]["decoders"], serde_json::json!(["zenbitmaps"]));
        assert!(cap_codecs.get("zenbitmaps").is_some());
    }
}
