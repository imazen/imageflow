# Imageflow Project Instructions

## Workspace Features & Architecture (Pure safe-Rust / ABI 3.3)

- `imageflow_core` is unconditionally `#![forbid(unsafe_code)]` with zero C/C++ codec dependencies (`zen-codecs`: `zenjpeg`, `mozjpeg-rs`, `zenpng`+`zenquant`, `zenwebp`, `zengif`, `zenavif`, `zenjxl`, `zenbitmaps`).
- Default features across `imageflow_core`, `imageflow`, `imageflow_abi`, and `imageflow_tool`: `zen-codecs`, `smart-crop` (`zensally 0.2` + `zensally-micro 0.2`, Pure safe-Rust, zero `tract`), and `zensr` (`zensr 0.1` `upscale-x4` + `zenjpeg` `fast-restoration` / `smart-restoration`).
- Optional features: `tiff` (`zentiff`, multi-page & BigTIFF decode; JPEG-in-TIFF awaits `zenjpeg 0.10.0`), `ico` (`zenbitmaps`, multi-size ICO decode), `raw` (`zenraw 0.4` DNG & Camera RAW decode), `moxcms` (alternative CMS backend alongside default `lcms`), `forbid-unsafe` (Pure safe-Rust across every non-FFI workspace crate), `schema-export`, `json-schema`, `mimalloc`, `process-testing`.
- HDR PQ/HLG inputs (CICP transfer 16/18) decode at native U16/F32 precision and tone-map to `RGBA8_SRGB` via `zenpixels-convert/bt2446a` (`PixelPlan`, `PeakSource::Measured`, OKLch soft gamut compression).
- Whenever `imageflow_types/src/**/*.rs` or `imageflow_core/src/json/**/*.rs` change, regenerate `openapi_schema_v1.json` + `.hash` with:
  `cargo test -p imageflow_core --features schema-export,json-schema --lib hash_files_relevant_to_schema_and_compare`

## SIMD & Dispatch Crates

`multiversion` is allowed in this project for autovectorization dispatch on scalar loops (e.g., `scaling.rs`). Prefer the defaults provided by `multiversed` for new code — use `multiversion` only where `multiversed` doesn't fit.

For explicit SIMD intrinsics, use `archmage` (already in use for `transpose.rs`).

## f32/f64 Clamping

**Do NOT replace `min(max(...))` patterns with `.clamp()` on floats.** `f32::clamp()` propagates NaN, while `min(max(...))` suppresses it. In image processing pipelines, NaN propagation turns a single bad pixel into a full-image corruption. The `min(max(...))` pattern is intentional NaN defense.

## Git Workflow

Always commit `cargo fmt` changes as a separate commit from code changes.

## Test Commands

All integration tests live in `imageflow_core/tests/integration/` as a single binary.

```bash
just test              # run all tests with nextest
just test-filter NAME  # run tests matching NAME
just test-create-baselines # CREATE_BASELINES=1 for brand-new visual tests (never replaces existing)
just test-update       # alias of test-create-baselines
just test-replace      # alias of test-create-baselines
just test-list         # list all test names
just test-build        # compile-check tests without running
```

Checksum baselines: `imageflow_core/tests/integration/visuals/*.checksums` (one line-format file
per suite: canvas, codec, color, composition, icc, idct, orientation, scaling, trim, watermark)
Reference images: `imageflow_core/tests/integration/visuals/images/<suite>/`

## Known Bugs

### FIXED on main, unreleased (2026-11-03) — #737: 2.3.1-rc01 overflows small host stacks (IIS worker crash) building moxcms LUT transforms
*Root-caused 2026-11-03 from the reporter's event log*: `w3wp.exe` died with `0xc00000fd` in
`imageflow.dll` 2.3.1-rc01 at offset `0x4cec17`, which the release PDB resolves to `__chkstk`. The
DLL's four largest frames (786,728 bytes each) are moxcms 0.8.1 `make_transformer_{3x3,4x3}_*`.
Their 8-bit instances reserve the 786,432-byte, 65,536-entry barycentric table that moxcms's
`create_binned` builds on the stack for the `BarycentricWeightScale::High` arm. That code exists only
with moxcms's `options` feature, which 4d2f7e6a enabled (first released in 2.3.1-rc01), and the space
is reserved whichever scale is selected: `Low` needs the same 800 KiB (768 KiB overflows, x86_64
Linux). IIS threads have 512 KB (x64) or 256 KB (x86), so the first CMYK JPEG (with or without a
profile) or RGB image with a LUT-only ICC profile in a worker process kills it, and Rapid-Fail
Protection disables the pool. 2.2.0-rc01 (lcms2) runs the CMYK JPEG on 256 KB threads. *Latest moxcms
(checked 2026-11-03):* 0.9.1, the newest release, and master 097dccf3a9 need the same 800 KiB; master
selects `Low` for every 8-bit transform, which does not shrink the frame. Allocating the table on the
heap (`create_binned-heap.patch`, 2 lines) cuts the need to 48 KiB with identical output. 8-bit `High`
and `Low` output is byte-identical on all three versions. Branch `heap-lookup-tables` of lilith/moxcms
(`6279765571`) removes every instance of the pattern in moxcms: no frame of 16 KiB or more in optimized builds
on 7 configurations, 16 KiB of stack or less in release, identical output. Upstream: moxcms issue 210 and PR 211, merged 2026-11-04 as 84104443 and
released in 0.9.2 (2026-11-07). **Fixed:** `imageflow_core` requires moxcms 0.9.2 (34ed0482). On 0.9.2 every
transform the stack probe tries builds and runs in 16 KiB of stack or less in release (48-64 KiB in debug), and no
function in any of 6 optimized builds reserves 16 KiB or more (`moxcms-stack-probe/results/*_2026-11-07.*`). Earlier
fixes, now gone: from 8a2ebd2e to 66ef5612 the three `create_transform_8bit` sites ran on a dedicated 4 MB thread, and
from 96ac239b to 34ed0482 the workspace pinned moxcms main in `[patch.crates-io]`. Regression tests: `small_stack.rs`
(whole jobs on 256 KB threads; on 0.8.1 without the thread, 3 of those 4 tests abort) and
`cmyk_transform_builds_on_a_small_stack`. Output: the pin changed 3 of 143 visual outputs, all CMYK JPEGs, by 1 level on
1 to 35 pixels; 0.9.2 changes more (visual checksum
entry below). Historical repro harness, symbolization and results are preserved in git history (`benchmarks/issue-737-iis-repro_2026-11-03/`).

### FIXED on main, unreleased (2026-11-04) — #737: JPEG with a CMYK ICC profile on YCbCr data failed to decode
The two images attached to #737 are 3-component JPEGs embedding the CMYK profile "U.S. Web Coated
(SWOP) v2". Decode failed with `ColorProfileError: ICC profile has CMYK color space but image data is
RGB` on 2.3.1-rc01. 2.2.0-rc01, 2.1.2-rc03 and 2.1.1-rc11 (lcms2) failed the same images with `Wrong
input color space on transform`.
**Fixed (809441a4):** `cms::transform_to_srgb` ignores a CMYK profile on non-CMYK data, for every decoder
and backend, so these images decode as if they had no profile. Both attachments now produce the same
PNG with and without `ignore_icc_errors=true`. Tests: `icc_mismatch.rs`, `test_png_cmyk_iccp_is_ignored`.

### FIXED on main, unreleased (2026-11-04) — translucent compositing regressed by the zenresize move (bc752d9f)
From bc752d9f (2026-04-20) until a5e0de2c, `resize_and_composite` blended translucent images wrongly: 50%
gray over black gave 128 instead of 93. Watermark tests differed from their human-verified references by
up to 217 levels; 2.1.2-rc01, 2.2.0-rc01 and 2.3.1-rc01 stay within 3, so no release has it. Causes:
zenresize's `next_output_row_f32` always un-premultiplies straight-alpha input whatever the output
descriptor asks for, and the code read the canvas's `alpha_meaningful` from the source. CI stayed green
because of the checksum self-comparison below. zenresize 0.3.1 (and its master, e3975fb) still ignores
`AlphaMode::Premultiplied` on f32 output; imageflow now requests and handles straight alpha. Tests:
`composite_tests` in `scaling.rs` check blended values numerically.

### FIXED (2026-12-22) — visual checksum tests pass any mismatch on a checkout without local references (CI included)
`check_visual_bitmap` and `check_visual_bytes` previously called `save_reference_if_missing(actual)` before
`check_hash_with_image`, and zensim-regress 0.3.1 `find_reference_image` returns the local
`visuals/images/<module>/<test>_<detail>.png` before downloading the authoritative reference. That directory
is gitignored and CI never populates it, so on a hash mismatch the output was compared with itself and the test
passed. This hid the compositing regression above for six months.

**Fixed:** `check_against_baselines` in `imageflow_core/tests/integration/common/mod.rs` now calls
`save_reference_if_missing` only after `CheckResult::Match` or `CheckResult::NoBaseline`, covered by four
regression tests in `baseline_check_tests`. With `lcms` as the default CMS (`refactor/cms-native-lcms`),
20 missing/corrupted/stale-alpha S3 references from `main`, 24 `*.lcms` anchors, 25 `*.moxcms` entries, and
16 newly human-verified anchors (17 sections: 12 zenresize LUT/rounding ±1–4 shifts, 2 compositing alpha-on-alpha/JPEG
shifts, and 3 lossy codec amplifications — `test_transparent_png_to_jpeg_constrain`, `test_webp_to_webp_quality`,
`test_problematic_png_lossy`) were verified and uploaded to S3 (`182/182` active anchors across `190` sections
confirmed valid PNGs on public S3). Previous pre-zenresize anchors are retained as retired (`x`) entries in
`.checksums` and remain on S3.

**Historical triage (2026-11-04 on `a5e0de2c` with `moxcms 0.8.1`, and 2026-11-07 on `moxcms 0.9.2`):**
At `bc752d9f` (the zenresize move), 24 tests shifted from their `bc752d9f^` baselines because zenresize uses a
4096-entry sRGB encoder table (vs 16384), an f16 row cache (vs f32), and a 12-bit integer path for opaque
images below 3x with Robidoux (`benchmarks/zenresize-vs-old-resizer_2026-11-04/`). Under `moxcms 0.9.2`
(`34ed0482`), its D50 white-point adaptation shifted 51 of 140 checks (`benchmarks/moxcms-0.9.2_2026-11-07/`);
switching default CMS back to pure safe-Rust `lcms` restored matches against the pre-moxcms baselines for
the ICC, rotation, and PNG tests.

**Remaining test-infra quirks (still open):**
- `test_trim_whitespace_with_padding` and `test_trim_whitespace_no_resize` share one reference (`oval-flow-0956d8f4f7`),
  and zensim-regress 0.3.1 `CachedFetcher::ensure` downloads straight to the cache path with `curl -o`, so a
  concurrent process can see a partial file (`CRC error`, `unexpected end of file`). It should download to a
  temporary file and rename.
- `global_manager` intentionally passes `update_mode = false` so existing baselines are never silently
  replaced; use `CREATE_BASELINES=1` (`just test-create-baselines`) for brand-new tests.
- Local references from before a baseline change stay stale and cause false failures; remove stale files under
  `imageflow_core/tests/integration/visuals/images/` after baseline updates.

### OPEN (2026-11-04) — zenresize output is further from exact than the resizer it replaced (bc752d9f, unreleased)
Against an f64 reference, at 2.56x with Robidoux, imageflow's output is off by 1 level on 4.60% of channels on a photo and
20.57% on a dark ramp. The old resizer, in 2.3.1-rc01, is off on 2.37% and 9.77%. No path exceeds 1 level on any input
tried. The old code is more biased, though: mean error -0.0237 and -0.0977 levels against -0.0068 and -0.0048. The final
sRGB encoder accounts for most of this: linear-srgb's 4096-entry table is too coarse in the darks. The float path with an
exact encoder is off on 0.53% and 0.13%. Accepting today's output as baselines would lock this in, and an encoder fix would
then need a second round of baselines. Measurements: `benchmarks/zenresize-vs-old-resizer_2026-11-04/`.

### FIXED (2026-07-19) — generic-quality double-mapping: ssim2 score was fed into the libjpeg-turbo-quality knob (WebP/JXL/AVIF)
*Found & source-verified 2026-06-24; re-verified live and FIXED 2026-07-19.* `auto.rs` passed
`generic_quality_ssim2(qp)` — an SSIMULACRA2 **score** — into `ZenEncoder::create_{webp,jxl,avif}`, which
forward it to zencodec `with_generic_quality(...)`. That trait knob is a **calibrated 0–100 libjpeg-turbo
quality** (`zencodec 0.1.24 traits/encoding.rs:54`), which each codec re-maps via its OWN calibration
(zenwebp `calibrated_webp_quality`, zenavif `calibrated_avif_quality`, jxl-encoder `calibrated_jxl_quality`
— all documented "Map generic quality (libjpeg-turbo scale) to … native quality"). Quality was mapped TWICE
through mismatched units: `High` deflated (intended webp native ≈91.3, delivered ≈85.9); low-q profiles
inflated — worst in the q5–q40 web range. **Fixed:** the three knob sites now pass the profile's
libjpeg-turbo quality via `zencodec_generic_quality` (= `approximate_quality_profile`);
`generic_quality_ssim2` is reserved for the zen JPEG path (`Quality::ApproxSsim2`, `zen_encoder.rs:88`),
which genuinely takes ssim2 units. Unit tests `quality_mapping_tests::*` (auto.rs) pin both mappings
(red-verified against the buggy mapping first: got 83.2 for `High`, expected 91.0). Encoded output changes
for quality_profile-driven WebP (zen-only build) and JXL/AVIF (zen-codecs builds) — intended; no in-tree
checksum baselines cover those paths (default CI build is c-codecs, where Jxl/Avif auto-select is disabled
via `FEATURES_IMPLEMENTED` and the zen WebP/JPEG arms don't compile).

### FIXED (2026-06-25) — animated WebP/AVIF/GIF decode+encode were uncancellable (`None` at frame sites)
*Found 2026-06-24, fixed 2026-06-25.* The animation frame loop passed `None` for the per-call stop at all four
sites (`render_next_frame_owned`, `push_frame`, `finish`); zengif/zenwebp/zenavif drop the job stop and honor
only that per-call arg, so animated WebP/AVIF/GIF couldn't be interrupted mid-flight (animated JXL was fine —
zenjxl carries the job stop). **Fixed:** the four sites now thread `Some(&stop as &dyn Stop)` — from
`c.cancellation_token()` on the two decode sites and the push site, and from a persisted `stop_token` field on
the encoder for `finish()` (which runs in `into_io`, where there is no `Context`). Verified: 20 animation +
10 gif-limit + 3 webp integration tests pass. (A deterministic *mid-frame* cancellation test stays impractical
without a codec pause-hook; the pre-call `return_if_cancelled!` gate already covers between-frame cancellation.)

### FIXED (2026-06-25) — `byte_ceiling` promoted the soft avg pre-flight threshold into a hard runtime cap
*Found 2026-06-24, fixed 2026-06-25.* `MemBudgetPolicy::byte_ceiling()` min'd over ALL three thresholds
including `require_est_bytes_below` — a soft pre-flight check on the **avg** estimate (`check_estimates` →
`peak_avg`) — and that ceiling became the codec's hard `max_memory_bytes` cap, so a caller who set only the
advisory avg threshold got a hard `B − buffer` cap and a mid-flight OOM-reject despite passing pre-flight.
**Fixed:** `byte_ceiling()` now min's over only the conservative thresholds (`require_est_max_bytes_below`,
`require_tracked_bytes_below`). Regression tests `byte_ceiling_excludes_soft_avg_threshold` +
`check_estimates_gates_on_the_right_metric` added (imageflow_types). Was mostly latent (all codec estimates 0).

### LOW / not-a-clear-bug — `High`-profile JPEG `gq > 85.0` chroma boundary (ZEN-ONLY build)
*Re-traced 2026-06-25 — the 2026-06-24 "MEDIUM regression / default High JPEG" framing was WRONG.* Facts that
hold: zen `create_jpeg` sets `full_chroma = gq > 85.0`; `High` → `generic_quality_ssim2 = 85.0` exactly (the
`(91.0, 85.0)` table knot), so `85.0 > 85.0` is false → 4:2:0. BUT: (1) this fires ONLY in the **zen-only
build** — the `auto.rs` JPEG arm routes the generic-quality path under `#[cfg(all(not(c-codecs), zen-codecs))]`;
the default `c-codecs` build encodes JPEG via the C `MozjpegEncoder`, and the runtime-picked `ZenJpegEncoder`
path (`auto.rs:143`) passes `generic_quality = None` → uses the `q > 90` branch, not this boundary. (2) The C
path's chroma is decided **content-adaptively** by `evalchroma::adjust_sampling(buf, {2,2}, chroma_quality)`
per image — a fixed `gq` threshold cannot match it regardless of `>` vs `>=`. So this is NOT a default-build
regression and NOT a clear bug; it's a heuristic-threshold calibration question confined to the zen-only JPEG
path. `gq >= 85.0` would flip High → 4:4:4 there, but whether that better approximates evalchroma is
content-dependent — needs corpus measurement, not a blind 1-char change.

### MEDIUM — single-frame PNG/WebP/AVIF/JXL decode ignores `max_threads`
*Source-verified 2026-06-24.* Only JPEG takes the buffered `run_pooled` path; PNG/WebP/AVIF/JXL single-frame
decode runs `job.push_decode(...)` on the ambient global rayon pool (`zen_decoder.rs:~932`), so
`ExecutionSecurity.max_threads` is silently violated for exactly the most-parallel decoders (rav1d/jxl-rs).
**Fix:** run the single-frame `push_decode` inside `install_pooled(&self.thread_pool, …)` (mind the `&mut`
bitmap-window sink — the closure must own/move it).

### LOW / interim (2026-06-24 audit)
- `v1/estimate` ignores `data.format` (`v1.rs:301` `let _ = &data.format;`) — encode side always 0, so the
  returned `EncodeEstimate` is decode-only. Part of the #728 seam (codecs return `ResourceEstimate::unknown()`).
- `check_estimates` `peak_max = …unwrap_or(peak_avg)` collapses the conservative gate onto the avg when a
  codec sets `est` but not `max` (`ResourceEstimate::new` does exactly that). Apply a conservatism factor or
  have codecs always set `max`.
- `LIBJPEG_TURBO_Q_TO_SSIM2` (`auto.rs:649`) duplicates the `QUALITY_HINTS.ssim2` column verbatim — second
  source of truth that will drift; generate one from the other.
- Per-decode eager rayon pool (`zen_decoder.rs:239`) built even for single-frame decodes that never use it;
  one-shot encode rebuilds a pool per call (`zen_encoder.rs:672`). Build lazily / reuse `self.thread_pool`.
- Zero tests for the budgeting/estimate math (`check_estimates`/`byte_ceiling`/`v1/estimate`) and zero for
  mid-flight cancellation. The `>=` reject boundary and the cap interaction are untested.

## Audit Notes (2026-06-22, "since v2.3.1-rc01" review)

- **CHANGELOG.md:13 is inaccurate**: claims `ExecutionSecurity` "gains … process timeout, and
  cooperative cancellation handles." The actual struct (`imageflow_types/src/lib.rs:1127-1144`) has
  ONLY size/byte/pixel limits — no timeout field, no cancellation handle. `JobOptions`
  (`lib.rs:1476`) is an empty `#[non_exhaustive]` placeholder. No process timeout exists anywhere.
- **CHANGELOG AVIF/HEIC drift**: AVIF decoder+encoder and BMP/PNM (`zenavif`/`zenbitmaps`) already
  SHIPPED in `1bb00db5` but are listed under "QUEUED BREAKING CHANGES" as if pending; **HEIC is
  genuinely absent** (no `heic` refs in `src/`). `ZenJxlDecoder` enum variant exists with no `zenjxl`
  dep (scaffolding). `f06b478b` (moxcms widen) is uncited; `8e6f2483`→`bd545d11` IDCT churn is invisible.
- **Privacy metadata = stripped by construction** (clean result): no encoder writes EXIF/XMP/IPTC/GPS;
  EXIF orientation is applied-to-pixels-then-dropped; no preserve-metadata option exists. Source ICC is
  read for the color transform but never re-embedded — output is plain sRGB-by-convention (only the C
  libpng path writes an sRGB marker, `codec_png_wrapper.c:420`).
- **Quality units**: only a codec-agnostic 0–100 scalar (`QualityProfile`, `lib.rs:644`) → static
  per-codec tables (`auto.rs:557-716 QUALITY_HINTS`). No metric-target unit (zensim/ssim2/butteraugli);
  `jxl.distance` is the only metric-flavored knob (JXL-only passthrough). The `ssim2` column in
  `QUALITY_HINTS` is internal DPR-math only, not a request unit. `zensim` is a **dev-dependency only**.
  `QualityIntent`/`codec_decisions.rs` (the richer design) is on branch `feat/zen-codecs-v3`, NOT HEAD,
  and still collapses to one `generic_quality` float — would need structural change for metric targeting.

## Delayed TODOs

- **ssim2↔quality table calibration — JPEG dials DONE, remaining axes still guessed.**
  - **DONE (2026-06-26):** `LIBJPEG_TURBO_Q_TO_SSIM2` in `imageflow_core/src/codecs/auto.rs` is now
    **measured** (24 anchors), and a companion `MOZJPEG_EVALCHROMA_Q_TO_SSIM2` (24 anchors,
    `#[allow(dead_code)]` until the JPEG path wires it) was added. Both are the median quality→SSIMULACRA2
    curve from an 81,552-cell sweep (codec-corpus 502 images × {64,256,1024,native≤4MP} × q5–q100 × 2
    encoders, fast-ssim2). Canonical copy + the `q_to_ssim2`/`ssim2_to_q`/`q_to_bpp` helpers + full
    provenance live in `zencodecs::quality_calibration` (zenpipe); raw Parquet at
    `/mnt/v/output/jpeg-q-ssim2-cal/2026-06-26/sweep.parquet`; docs + rosetta CSVs in
    `imageflow/benchmarks/jpeg-q-ssim2-2026-06-26/`.
  - **STILL UNCALIBRATED:** the `ssim2` column of `QUALITY_HINTS` (the DPR/quality-scalar math) has NO
    empirical backing. The measured tables cover **JPEG dials only** — WebP/AVIF/JXL quality→ssim2 were
    NOT swept, so the generic-quality target for those codecs is still a guess.
  - **FIXED (2026-07-19) — the double-mapping correctness bug** (see the Known Bugs entry above):
    auto.rs now feeds `with_generic_quality` the profile's *libjpeg-turbo 0–100 dial*
    (`zencodec_generic_quality`); the ssim2-unit `generic_quality_ssim2` is reserved for the JPEG
    `ApproxSsim2` path. Remaining follow-up: sweep WebP/AVIF/JXL to calibrate their own quality→ssim2
    curves the way JPEG's dials now are (the codecs' internal libjpeg-q→native tables are CID22-512
    medians; imageflow-side per-codec ssim2 columns in `QUALITY_HINTS` are still guesses, per the
    bullet above).

- **Issue #728 zencodec passthrough (currently interim heuristic).** The `target=fast|optimal` +
  balance directive and `is_optimal`/optimality-headroom annotations are implemented in imageflow with
  an INTERIM local cost/RD heuristic (`auto.rs`), because zencodec 0.1.19 exposes no encode
  resource-estimate, no candidate-`ImageFormat` selector, and no optimality API. zencodec 0.1.24 adds
  `EncoderConfig::estimate_encode_resources` plumbing but every codec returns `ResourceEstimate::unknown()`.
  Full passthrough needs: (1) imageflow on zencodec ≥ the release that ships real
  `estimate_encode_resources` impls in zenavif/zenjpeg/zenwebp/zenjxl, and (2) NEW zencodec APIs (a
  candidate-format selector + optimality/would-not-improve determination) that exist in no version yet.
  Replace the interim seams (marked `// TODO(#728): zencodec passthrough`) when those land.

- **Licensing/caching module**: `imageflow_helpers/src/unused/` (~2300 lines of draft licensing, caching, and polling code, parked by `530ae36c` in 2020) was **deleted on 2026-08-29** (`4aeac651`). `lib.rs` never declared the module, so none of it — including three `#[test]`s — had ever been compiled, and it could not have been: `mod.rs` imports `super::pollster` while `pollster.rs` is a sibling that is never declared as a module, and it imports `parking_lot` and `lockless`, neither of which the manifest carries. `git show 4aeac651^:imageflow_helpers/src/unused/mod.rs` (and siblings) if it is ever wanted again; it would need modernization and a working module tree either way.
