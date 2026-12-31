//! Runtime allocation-delta, dead-bitmap, animation-flatness, and panic-unwind
//! leak screening for `imageflow_core`.
//!
//! Installed in its own dedicated integration test binary with a single
//! `#[test]` entrypoint so process-wide `#[global_allocator]` counts are never
//! perturbed by unrelated parallel test threads.

// When `mimalloc` is active (and not overridden by `forbid-unsafe`), `imageflow_helpers`
// already installs `#[global_allocator] static GLOBAL: MiMalloc`, which conflicts with
// this binary's `CountingAlloc` global allocator.
#![cfg(not(all(feature = "mimalloc", not(feature = "forbid-unsafe"))))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{fence, AtomicIsize, Ordering};

use imageflow_core::Context;
use imageflow_types as s;

struct CountingAlloc {
    live_bytes: AtomicIsize,
    live_blocks: AtomicIsize,
}

impl CountingAlloc {
    const fn new() -> Self {
        Self { live_bytes: AtomicIsize::new(0), live_blocks: AtomicIsize::new(0) }
    }

    fn snapshot(&self) -> (isize, isize, Option<usize>) {
        fence(Ordering::SeqCst);
        let bytes = self.live_bytes.load(Ordering::Acquire);
        let blocks = self.live_blocks.load(Ordering::Acquire);
        let threads = linux_thread_count();
        (bytes, blocks, threads)
    }
}

#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            self.live_bytes.fetch_add(layout.size() as isize, Ordering::Relaxed);
            self.live_blocks.fetch_add(1, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            self.live_bytes.fetch_add(layout.size() as isize, Ordering::Relaxed);
            self.live_blocks.fetch_add(1, Ordering::Relaxed);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        self.live_bytes.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        self.live_blocks.fetch_sub(1, Ordering::Relaxed);
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            self.live_bytes
                .fetch_add(new_size as isize - layout.size() as isize, Ordering::Relaxed);
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc::new();

fn linux_thread_count() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        use std::fs::File;
        use std::io::Read;
        let mut f = File::open("/proc/self/status").ok()?;
        let mut buf = [0u8; 4096];
        let n = f.read(&mut buf).ok()?;
        let text = std::str::from_utf8(&buf[..n]).ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Threads:") {
                return rest.trim().parse::<usize>().ok();
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn assert_no_leak(name: &str, warmup: usize, iterations: usize, mut op: impl FnMut()) {
    for _ in 0..warmup {
        op();
    }
    let (b0, blk0, t0) = ALLOC.snapshot();
    for _ in 0..iterations {
        op();
    }
    let (b1, blk1, t1) = ALLOC.snapshot();
    let db = b1 - b0;
    let dblk = blk1 - blk0;
    let dt = match (t1, t0) {
        (Some(a), Some(b)) => Some(a as isize - b as isize),
        _ => None,
    };
    assert!(
        db == 0 && dblk == 0 && dt.is_none_or(|d| d == 0),
        "[{name}] leak detected over {iterations} iterations (after {warmup} warmup): \
         delta_live_bytes={db}, delta_live_blocks={dblk}, delta_threads={dt:?}"
    );
}

/// Build a valid multi-frame animated GIF89a in memory (no external fixtures).
fn make_animated_gif(width: u16, height: u16, frames: usize) -> Vec<u8> {
    let mut gif = Vec::new();
    gif.extend_from_slice(b"GIF89a");
    gif.extend_from_slice(&width.to_le_bytes());
    gif.extend_from_slice(&height.to_le_bytes());
    gif.push(0x80); // Global color table, 2 entries
    gif.push(0x00);
    gif.push(0x00);
    gif.extend_from_slice(&[0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF]);

    // Netscape 2.0 looping extension
    gif.extend_from_slice(&[
        0x21, 0xFF, 0x0B, b'N', b'E', b'T', b'S', b'C', b'A', b'P', b'E', b'2', b'.', b'0', 0x03,
        0x01, 0x00, 0x00, 0x00,
    ]);

    for _ in 0..frames {
        // Graphic Control Extension (delay 4 = 40ms)
        gif.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00, 0x04, 0x00, 0x00, 0x00]);
        // Image descriptor
        gif.push(0x2C);
        gif.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        gif.extend_from_slice(&width.to_le_bytes());
        gif.extend_from_slice(&height.to_le_bytes());
        gif.push(0x00);
        // LZW min code size = 2; exact 3-bit codes for 4 pixels of color 0:
        // Clear(4)=100, 0=000, 0=000, [0,0](6)=110, EOI(5)=101 -> [0x04, 0x5C].
        gif.push(0x02);
        gif.push(0x02);
        gif.extend_from_slice(&[0x04, 0x5C]);
        gif.push(0x00);
    }

    gif.push(0x3B);
    gif
}

/// Produce a small valid PNG via imageflow itself.
fn make_sample_png() -> Vec<u8> {
    let mut ctx = Context::create().unwrap();
    let job = s::Build001 {
        builder_config: None,
        io: vec![s::IoObject {
            io_id: 1,
            direction: s::IoDirection::Out,
            io: s::IoEnum::OutputBuffer,
        }],
        framewise: s::Framewise::Steps(vec![
            s::Node::CreateCanvas {
                w: 32,
                h: 24,
                format: s::PixelFormat::Bgra32,
                color: s::Color::Srgb(s::ColorSrgb::Hex("336699ff".to_string())),
            },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
            },
        ]),
    };
    let _ = ctx.build_1(job).unwrap();
    ctx.take_output_buffer(1).unwrap()
}

#[test]
fn imageflow_leak_screening_suite() {
    let sample_png = make_sample_png();
    let gif_4 = make_animated_gif(2, 2, 4);
    let gif_16 = make_animated_gif(2, 2, 16);

    // 1. Still decode -> resize -> encode: 0 retained bitmaps on Context after build,
    //    and 0 leaked bytes / blocks / threads across iterations.
    assert_no_leak("still_decode_resize_encode", 2, 6, || {
        let mut ctx = Context::create().unwrap();
        ctx.add_copied_input_buffer(0, &sample_png).unwrap();
        let job = s::Build001 {
            builder_config: None,
            io: vec![s::IoObject {
                io_id: 1,
                direction: s::IoDirection::Out,
                io: s::IoEnum::OutputBuffer,
            }],
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Resample2D { w: 16, h: 12, hints: None },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
                },
            ]),
        };
        let _ = ctx.build_1(job).unwrap();
        assert_eq!(
            ctx.borrow_bitmaps().unwrap().len(),
            0,
            "all intermediate bitmaps must be freed before Context drop"
        );
        let out = ctx.take_output_buffer(1).unwrap();
        assert!(!out.is_empty());
    });

    // 2. Animation multi-frame flatness: 4-frame and 16-frame GIFs leave 0
    //    retained bitmaps on Context and 0 leaked bytes/blocks/threads.
    assert_no_leak("animation_multiframe_flatness", 2, 5, || {
        for (gif_bytes, expected_frames) in [(&gif_4, 4usize), (&gif_16, 16usize)] {
            let mut ctx = Context::create().unwrap();
            ctx.add_copied_input_buffer(0, gif_bytes).unwrap();
            let job = s::Build001 {
                builder_config: None,
                io: vec![s::IoObject {
                    io_id: 1,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                }],
                framewise: s::Framewise::Steps(vec![
                    s::Node::Decode { io_id: 0, commands: None },
                    s::Node::Resample2D { w: 4, h: 4, hints: None },
                    s::Node::Encode { io_id: 1, preset: s::EncoderPreset::Gif },
                ]),
            };
            let res = ctx.build_1(job).unwrap();
            let frame_count = match res {
                s::ResponsePayload::BuildResult(jr) | s::ResponsePayload::JobResult(jr) => {
                    jr.performance.as_ref().map(|p| p.frames.len()).unwrap_or(0)
                }
                other => panic!("unexpected response: {other:?}"),
            };
            assert_eq!(frame_count, expected_frames);
            assert_eq!(
                ctx.borrow_bitmaps().unwrap().len(),
                0,
                "execute_many must free per-frame bitmaps between frames"
            );
            let out = ctx.take_output_buffer(1).unwrap();
            assert!(!out.is_empty());
        }
    });

    // 3. Captured bitmap preservation: CaptureBitmapKey retains ONLY the
    //    captured bitmap while still freeing other dead bitmaps, and drops
    //    cleanly with Context.
    assert_no_leak("captured_bitmap_preserved", 2, 5, || {
        let mut ctx = Context::create().unwrap();
        ctx.add_copied_input_buffer(0, &sample_png).unwrap();
        let exec = s::Execute001 {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: None,
            job_options: None,
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Resample2D { w: 16, h: 12, hints: None },
                s::Node::CaptureBitmapKey { capture_id: 7 },
            ]),
        };
        let _ = ctx.execute_1(exec).unwrap();
        let captured = ctx.get_captured_bitmap_key(7).expect("captured bitmap key must exist");
        assert_eq!(
            ctx.borrow_bitmaps().unwrap().len(),
            1,
            "only the captured bitmap should remain live"
        );
        let bitmaps = ctx.borrow_bitmaps().unwrap();
        let bm = bitmaps.try_borrow_mut(captured).unwrap();
        assert_eq!((bm.w(), bm.h()), (16, 12));
    });

    // 4. Reused Context error & panic-unwind safety: neither failed graphs nor
    //    caught panics leave leaked bitmaps, bytes, blocks, or threads behind.
    {
        type PanicHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send>;
        struct HookGuard(Option<PanicHook>);
        impl Drop for HookGuard {
            fn drop(&mut self) {
                if let Some(prev) = self.0.take() {
                    std::panic::set_hook(prev);
                }
            }
        }
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let _hook = HookGuard(Some(prev));

        assert_no_leak("panic_unwind_clean_drop", 2, 6, || {
            let res = catch_unwind(AssertUnwindSafe(|| {
                let mut ctx = Context::create().unwrap();
                ctx.add_copied_input_buffer(0, &sample_png).unwrap();
                let exec = s::Execute001 {
                    graph_recording: Some(s::Build001GraphRecording::off()),
                    security: None,
                    job_options: None,
                    framewise: s::Framewise::Steps(vec![
                        s::Node::Decode { io_id: 0, commands: None },
                        s::Node::CaptureBitmapKey { capture_id: 1 },
                    ]),
                };
                let _ = ctx.execute_1(exec).unwrap();
                panic!("simulated caller panic after execute");
            }));
            assert!(res.is_err());
        });
    }

    // 5. Corrupt input error path leaves 0 bitmaps and 0 leaked bytes/blocks.
    assert_no_leak("corrupt_input_error_path", 2, 6, || {
        let mut ctx = Context::create().unwrap();
        ctx.add_copied_input_buffer(0, b"not a valid image payload").unwrap();
        let job = s::Build001 {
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
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
                },
            ]),
        };
        assert!(ctx.build_1(job).is_err());
        assert_eq!(ctx.borrow_bitmaps().unwrap().len(), 0);
    });
}
