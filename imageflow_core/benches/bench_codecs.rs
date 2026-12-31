//! Codec benchmarks for Pure safe-Rust zen decoders and encoders.

use imageflow_core::{Context, NamedDecoders};
use imageflow_types as s;
use zenbench::prelude::*;

// ---------------------------------------------------------------------------
// Fixture generation
// ---------------------------------------------------------------------------

/// Build a raw BGRA gradient bitmap. Deterministic, no RNG.
fn make_bgra_gradient(w: u32, h: u32) -> Vec<u8> {
    let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h {
        for x in 0..w {
            let i = ((y as usize) * (w as usize) + (x as usize)) * 4;
            // Cheap gradient that still compresses non-trivially.
            let r = ((x * 255) / w.max(1)) as u8;
            let g = ((y * 255) / h.max(1)) as u8;
            let b = ((x.wrapping_add(y).wrapping_mul(3)) & 0xFF) as u8;
            buf[i] = b;
            buf[i + 1] = g;
            buf[i + 2] = r;
            buf[i + 3] = 0xFF;
        }
    }
    buf
}

/// Build a PNG fixture using imageflow's own encoder pipeline.
/// Uses CreateCanvas + FillRect as source to keep fixtures self-contained.
fn encode_fixture(w: u32, h: u32, preset: s::EncoderPreset) -> Vec<u8> {
    let mut ctx = Context::create().unwrap();
    ctx.add_output_buffer(1).unwrap();

    // Build a checkerboard via two FillRects so the compressed output isn't
    // trivially tiny (a single solid colour encodes to a handful of bytes
    // and makes decode benches noisy).
    let half_w = (w / 2).max(1);
    let mut steps = vec![s::Node::CreateCanvas {
        w: w as usize,
        h: h as usize,
        format: s::PixelFormat::Bgra32,
        color: s::Color::Srgb(s::ColorSrgb::Hex("FF8040FF".to_string())),
    }];
    for ty in 0..8u32 {
        for tx in 0..8u32 {
            if (tx + ty) % 2 == 0 {
                continue;
            }
            let x1 = (w * tx) / 8;
            let y1 = (h * ty) / 8;
            let x2 = (w * (tx + 1)) / 8;
            let y2 = (h * (ty + 1)) / 8;
            steps.push(s::Node::FillRect {
                x1,
                y1,
                x2,
                y2,
                color: s::Color::Srgb(s::ColorSrgb::Hex("204080FF".to_string())),
            });
        }
    }
    let _ = half_w;
    steps.push(s::Node::Encode { io_id: 1, preset });

    let execute = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        job_options: None,
        framewise: s::Framewise::Steps(steps),
    };
    ctx.execute_1(execute).unwrap();
    ctx.take_output_buffer(1).unwrap()
}

fn png_fixture(w: u32, h: u32) -> Vec<u8> {
    encode_fixture(
        w,
        h,
        s::EncoderPreset::Libpng { depth: None, matte: None, zlib_compression: Some(3) },
    )
}

fn jpeg_fixture(w: u32, h: u32) -> Vec<u8> {
    encode_fixture(
        w,
        h,
        s::EncoderPreset::Mozjpeg { quality: Some(85), progressive: Some(false), matte: None },
    )
}

fn webp_fixture(w: u32, h: u32) -> Vec<u8> {
    encode_fixture(w, h, s::EncoderPreset::WebPLossy { quality: 80.0 })
}

fn gif_fixture(w: u32, h: u32) -> Vec<u8> {
    encode_fixture(w, h, s::EncoderPreset::Gif)
}

// ---------------------------------------------------------------------------
// Bench helpers
// ---------------------------------------------------------------------------

/// Sizes to bench. Kept modest so the full suite completes in a few minutes.
const SIZES: &[(u32, u32)] = &[(256, 256), (1024, 1024), (4096, 4096)];

/// Construct an `EnabledCodecs` that prefers `preferred` and drops each
/// decoder in `disable`.
fn configure_decoders(ctx: &mut Context, preferred: NamedDecoders, disable: &[NamedDecoders]) {
    ctx.enabled_codecs.prefer_decoder(preferred);
    for d in disable {
        ctx.enabled_codecs.disable_decoder(*d);
    }
}

/// Run a decode-only job: Decode(io_id=0) as terminal node.
fn decode_only_job(fixture: &[u8]) {
    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, fixture.to_vec()).unwrap();
    let execute = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        job_options: None,
        framewise: s::Framewise::Steps(vec![s::Node::Decode { io_id: 0, commands: None }]),
    };
    ctx.execute_1(execute).unwrap();
}

fn decode_with_config(fixture: &[u8], preferred: NamedDecoders, disable: &[NamedDecoders]) {
    let mut ctx = Context::create().unwrap();
    configure_decoders(&mut ctx, preferred, disable);
    ctx.add_input_vector(0, fixture.to_vec()).unwrap();
    let execute = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        job_options: None,
        framewise: s::Framewise::Steps(vec![s::Node::Decode { io_id: 0, commands: None }]),
    };
    ctx.execute_1(execute).unwrap();
}

fn _unused_warning_suppress() {
    decode_only_job(&[]);
}

/// Encode a synthetic canvas with `preset` and drop the output.
fn encode_job(w: u32, h: u32, preset: s::EncoderPreset) {
    let _bytes = encode_fixture(w, h, preset);
}

// ---------------------------------------------------------------------------
// Decode benches
// ---------------------------------------------------------------------------

fn bench_jpeg_decode(suite: &mut Suite) {
    suite.group("jpeg_decode", |g| {
        for &(w, h) in SIZES {
            let fixture = jpeg_fixture(w, h);
            let pixels = (w as u64) * (h as u64);
            g.throughput(Throughput::Elements(pixels));

            #[cfg(feature = "zen-codecs")]
            {
                let f = fixture.clone();
                g.bench(format!("zen_{w}x{h}"), move |b| {
                    b.iter(|| decode_with_config(&f, NamedDecoders::ZenJpegDecoder, &[]))
                });
            }
        }
    });
}

fn bench_png_decode(suite: &mut Suite) {
    suite.group("png_decode", |g| {
        for &(w, h) in SIZES {
            let fixture = png_fixture(w, h);
            let pixels = (w as u64) * (h as u64);
            g.throughput(Throughput::Elements(pixels));

            #[cfg(feature = "zen-codecs")]
            {
                let f = fixture.clone();
                g.bench(format!("zen_{w}x{h}"), move |b| {
                    b.iter(|| decode_with_config(&f, NamedDecoders::ZenPngDecoder, &[]))
                });
            }
        }
    });
}

fn bench_webp_decode(suite: &mut Suite) {
    suite.group("webp_decode", |g| {
        for &(w, h) in SIZES {
            let fixture = webp_fixture(w, h);
            let pixels = (w as u64) * (h as u64);
            g.throughput(Throughput::Elements(pixels));

            #[cfg(feature = "zen-codecs")]
            {
                let f = fixture.clone();
                g.bench(format!("zen_{w}x{h}"), move |b| {
                    b.iter(|| decode_with_config(&f, NamedDecoders::ZenWebPDecoder, &[]))
                });
            }
        }
    });
}

fn bench_gif_decode(suite: &mut Suite) {
    suite.group("gif_decode", |g| {
        for &(w, h) in SIZES {
            let fixture = gif_fixture(w, h);
            let pixels = (w as u64) * (h as u64);
            g.throughput(Throughput::Elements(pixels));

            #[cfg(feature = "gif")]
            {
                let f = fixture.clone();
                g.bench(format!("zen_{w}x{h}"), move |b| {
                    b.iter(|| decode_with_config(&f, NamedDecoders::ZenGifDecoder, &[]))
                });
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Encode benches
// ---------------------------------------------------------------------------

fn bench_jpeg_encode(suite: &mut Suite) {
    suite.group("jpeg_encode", |g| {
        for &(w, h) in SIZES {
            let pixels = (w as u64) * (h as u64);
            g.throughput(Throughput::Elements(pixels));

            #[cfg(feature = "zen-codecs")]
            g.bench(format!("libjpegturbo_q85_{w}x{h}"), move |b| {
                b.iter(|| {
                    encode_job(
                        w,
                        h,
                        s::EncoderPreset::LibjpegTurbo {
                            quality: Some(85),
                            progressive: Some(false),
                            optimize_huffman_coding: None,
                            matte: None,
                        },
                    )
                })
            });
        }
    });
}

fn bench_jpeg_encode_mozjpegrs(suite: &mut Suite) {
    suite.group("jpeg_encode_mozjpegrs", |g| {
        for &(w, h) in SIZES {
            let pixels = (w as u64) * (h as u64);
            g.throughput(Throughput::Elements(pixels));

            #[cfg(feature = "zen-codecs")]
            g.bench(format!("mozjpeg_preset_q85_{w}x{h}"), move |b| {
                b.iter(|| {
                    encode_job(
                        w,
                        h,
                        s::EncoderPreset::Mozjpeg {
                            quality: Some(85),
                            progressive: Some(true),
                            matte: None,
                        },
                    )
                })
            });
        }
    });
}

fn bench_png_encode(suite: &mut Suite) {
    suite.group("png_encode", |g| {
        for &(w, h) in SIZES {
            let pixels = (w as u64) * (h as u64);
            g.throughput(Throughput::Elements(pixels));

            g.bench(format!("libpng_z3_{w}x{h}"), move |b| {
                b.iter(|| {
                    encode_job(
                        w,
                        h,
                        s::EncoderPreset::Libpng {
                            depth: None,
                            matte: None,
                            zlib_compression: Some(3),
                        },
                    )
                })
            });

            g.bench(format!("lodepng_{w}x{h}"), move |b| {
                b.iter(|| {
                    encode_job(w, h, s::EncoderPreset::Lodepng { maximum_deflate: Some(false) })
                })
            });
        }
    });
}

fn bench_webp_encode(suite: &mut Suite) {
    suite.group("webp_encode", |g| {
        for &(w, h) in SIZES {
            let pixels = (w as u64) * (h as u64);
            g.throughput(Throughput::Elements(pixels));

            g.bench(format!("lossy_q80_{w}x{h}"), move |b| {
                b.iter(|| encode_job(w, h, s::EncoderPreset::WebPLossy { quality: 80.0 }))
            });

            g.bench(format!("lossless_{w}x{h}"), move |b| {
                b.iter(|| encode_job(w, h, s::EncoderPreset::WebPLossless))
            });
        }
    });
}

fn bench_gif_encode(suite: &mut Suite) {
    suite.group("gif_encode", |g| {
        // GIF is cheapest; a 4096² fixture is overkill.
        for &(w, h) in &[(256u32, 256u32), (1024, 1024)] {
            let pixels = (w as u64) * (h as u64);
            g.throughput(Throughput::Elements(pixels));
            g.bench(format!("gif_{w}x{h}"), move |b| {
                b.iter(|| encode_job(w, h, s::EncoderPreset::Gif))
            });
        }
    });
}

// Silence dead-code warning for make_bgra_gradient if unused in some cfg.
#[allow(dead_code)]
fn _keep_helpers_alive() {
    let _ = make_bgra_gradient(1, 1);
    _unused_warning_suppress();
}

zenbench::main!(
    bench_jpeg_decode,
    bench_png_decode,
    bench_webp_decode,
    bench_gif_decode,
    bench_jpeg_encode,
    bench_jpeg_encode_mozjpegrs,
    bench_png_encode,
    bench_webp_encode,
    bench_gif_encode,
);
