use imageflow_core::{here, nerror};
#[allow(unused_imports)]
use imageflow_helpers as hlp;
use imageflow_types as s;

#[macro_use]
pub mod macros;
pub mod upload_tracker;

use imageflow_core::graphics::bitmaps::Bitmap;
use imageflow_core::{Context, ErrorKind, FlowError};
use std::io::Write as _;
use std::path::Path;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{self, panic};

use imageflow_core::BitmapKey;
use imageflow_types::ResponsePayload;
use std::time::Duration;
use zensim_regress::checksums::{CheckResult, ChecksumManager};
pub use zensim_regress::Tolerance;

/// Process-wide test init. Called lazily before any test needs a Context.
/// Defaults to `Both` mode (`lcms` canonical, `moxcms` compared when enabled).
/// Set `IMAGEFLOW_CMS=lcms|moxcms|both` to select a specific CMS backend category.
pub fn test_init() {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let backend = match std::env::var("IMAGEFLOW_CMS")
            .ok()
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            None | Some("") | Some("both") => imageflow_core::CmsBackend::Both,
            Some("lcms") => imageflow_core::CmsBackend::Lcms,
            Some("moxcms") => imageflow_core::CmsBackend::Moxcms,
            Some(other) => {
                panic!("Invalid IMAGEFLOW_CMS={other:?}; expected one of: lcms, moxcms, both")
            }
        };
        imageflow_core::CmsBackend::set_process_default(backend);
        imageflow_core::CmsBackend::enable_stderr_diagnostics();
    });
}

/// Active CMS hash category for visual regression checksums.
///
/// `lcms` hashes are expected to remain bit-stable across releases and platforms.
/// `moxcms` hashes live in a separate category (`*.moxcms.checksums`) because
/// `moxcms` output can shift slightly between upstream releases.
fn cms_hash_category() -> &'static str {
    match imageflow_core::CmsBackend::process_default() {
        imageflow_core::CmsBackend::Moxcms => "moxcms",
        _ => "lcms",
    }
}

/// Resolve the `.checksums` module stem for a test under the active CMS category.
///
/// When `{module}.{category}.checksums` exists (e.g. `icc.lcms.checksums` or
/// `orientation.moxcms.checksums`):
/// - If no shared `{module}.checksums` exists, all tests in `module` use
///   `{module}.{category}`.
/// - If a shared `{module}.checksums` also exists, tests that have a section in
///   `{module}.{category}.checksums` use it; non-CMS tests in the same module
///   stay in shared `{module}.checksums` without duplication.
fn resolve_checksum_module(
    manager: &ChecksumManager,
    module: &str,
    test_name: &str,
    detail: &str,
) -> String {
    resolve_checksum_module_for_category(manager, module, test_name, detail, cms_hash_category())
}

fn resolve_checksum_module_for_category(
    manager: &ChecksumManager,
    module: &str,
    test_name: &str,
    detail: &str,
    category: &str,
) -> String {
    let categorized = format!("{module}.{category}");
    if manager.has_module(&categorized) {
        if !manager.has_module(module) {
            return categorized;
        }
        let path = manager.module_path(&categorized);
        if let Ok(file) = zensim_regress::checksums::ChecksumsFile::read_from(&path)
            && file.find_section(test_name, detail).is_some()
        {
            return categorized;
        }
    }
    module.to_string()
}

#[cfg(test)]
mod cms_hash_category_tests {
    use super::*;

    #[test]
    fn checksum_categories_isolate_lcms_and_moxcms() {
        let manager = global_manager();
        // `icc` has dedicated lcms and moxcms category files (no shared icc.checksums).
        assert_eq!(
            resolve_checksum_module_for_category(
                manager,
                "icc",
                "test_icc_adobe_rgb_resize",
                "adobergb_resize_400",
                "lcms",
            ),
            "icc.lcms"
        );
        assert_eq!(
            resolve_checksum_module_for_category(
                manager,
                "icc",
                "test_icc_adobe_rgb_resize",
                "adobergb_resize_400",
                "moxcms",
            ),
            "icc.moxcms"
        );
        // `orientation` splits only the CMS-diverging sections; non-CMS tests stay shared.
        assert_eq!(
            resolve_checksum_module_for_category(
                manager,
                "orientation",
                "test_jpeg_rotation",
                "Landscape_4",
                "lcms",
            ),
            "orientation.lcms"
        );
        assert_eq!(
            resolve_checksum_module_for_category(
                manager,
                "orientation",
                "test_jpeg_rotation",
                "Landscape_4",
                "moxcms",
            ),
            "orientation.moxcms"
        );
        assert_eq!(
            resolve_checksum_module_for_category(
                manager,
                "orientation",
                "test_jpeg_rotation",
                "Landscape_1",
                "lcms",
            ),
            "orientation"
        );
        // Non-CMS modules always stay shared.
        assert_eq!(
            resolve_checksum_module_for_category(
                manager,
                "canvas",
                "test_crop_red_canvas",
                "blue_strip",
                "moxcms",
            ),
            "canvas"
        );
    }
}

/// Global `ChecksumManager`, shared across all test threads.
///
/// Configured with hardcoded S3 defaults for imageflow reference images,
/// env var overrides, diff output directory, and manifest from env.
/// Replaces the old `ChecksumCtx` + `ChecksumAdapter` + `global_manifest()`.
pub fn global_manager() -> &'static ChecksumManager {
    use std::sync::OnceLock;
    static MANAGER: OnceLock<ChecksumManager> = OnceLock::new();
    MANAGER.get_or_init(|| {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let checksums_dir = manifest_dir.join("tests/integration/visuals");
        let workspace_root = manifest_dir.parent().expect("CARGO_MANIFEST_DIR has no parent");

        // Remote storage with hardcoded S3 defaults
        let cache_dir = checksums_dir.join(".remote-cache");
        let download_url = std::env::var("REGRESS_REFERENCE_URL")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                "https://s3-us-west-2.amazonaws.com/imageflow-resources/visual_test_checksums"
                    .to_string()
            });
        let upload_prefix = std::env::var("REGRESS_UPLOAD_PREFIX")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| Some("s3://imageflow-resources/visual_test_checksums".to_string()));
        let upload_enabled =
            std::env::var("UPLOAD_REFERENCES").is_ok_and(|v| v == "1" || v == "true");

        let remote = zensim_regress::remote::ReferenceStorage::new(
            download_url,
            upload_prefix,
            upload_enabled,
            cache_dir,
        );

        // Diff output directory — prefer /mnt/v/output/imageflow/diffs if it exists,
        // otherwise fall back to .image-cache/diffs in the workspace.
        let preferred_diff_dir = Path::new("/mnt/v/output/imageflow/diffs");
        let diff_dir = if preferred_diff_dir.exists() {
            preferred_diff_dir.to_path_buf()
        } else {
            workspace_root.join(".image-cache/diffs")
        };
        let _ = std::fs::create_dir_all(&diff_dir);

        // Never use update_mode — it prunes old baselines and replaces them.
        // WithinTolerance passes tests without writing to disk.
        // New baselines are created only via CREATE_BASELINES=1 (handled in handle_check_result).
        let mut manager = ChecksumManager::with_modes(&checksums_dir, false)
            .with_remote_storage(remote)
            .with_diff_output(diff_dir)
            .with_manifest_from_env();
        // CI sets REGRESS_MANIFEST_DIR rather than REGRESS_MANIFEST_PATH.
        // Fall back to `<REGRESS_MANIFEST_DIR>/integration.tsv` when
        // REGRESS_MANIFEST_PATH is unset so CI manifests are actually written.
        let has_manifest_path = std::env::var("REGRESS_MANIFEST_PATH").is_ok_and(|v| !v.is_empty());
        if !has_manifest_path
            && let Ok(dir) = std::env::var("REGRESS_MANIFEST_DIR")
            && !dir.is_empty()
        {
            let path = PathBuf::from(dir).join("integration.tsv");
            match zensim_regress::manifest::ManifestWriter::open(&path) {
                Ok(writer) => {
                    manager = manager.with_manifest(std::sync::Arc::new(writer));
                }
                Err(e) => {
                    eprintln!("Warning: failed to open manifest at {}: {e}", path.display());
                }
            }
        }
        manager
    })
}

/// Returns true if `CREATE_BASELINES=1` env var is set.
/// This only allows creating entries for brand-new tests — never replaces existing baselines.
pub fn create_baselines_mode() -> bool {
    static MODE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| std::env::var("CREATE_BASELINES").is_ok_and(|v| v == "1" || v == "true"))
}

/// Check `actual` against the stored baselines. Returns true on pass, panics on fail.
///
/// On a hash mismatch the manager compares `actual` with the local reference if one exists,
/// and otherwise with the authoritative reference from remote storage. `actual` is therefore
/// saved as the local reference only after it matches a baseline hash or becomes a new
/// baseline. Saving it any earlier would compare it with itself and pass any mismatch.
fn check_against_baselines(
    manager: &ChecksumManager,
    identity: &TestIdentity,
    detail: &str,
    hash: &str,
    actual: &impl zensim::ImageSource,
    tolerance: &Tolerance,
) -> bool {
    let module = resolve_checksum_module(manager, identity.module, identity.func_name, detail);
    let result = manager.check_hash_with_image(
        &module,
        identity.func_name,
        detail,
        hash,
        actual,
        Some(tolerance),
    );
    let passed = handle_check_result(&result);
    // In CREATE_BASELINES mode, write the entry for brand-new tests
    if passed && let Ok(CheckResult::NoBaseline { .. }) = &result {
        manager
            .accept(&module, identity.func_name, detail, hash, None, None, None, "new-baseline")
            .expect("Failed to write new baseline entry");
    }
    if passed && matches!(result, Ok(CheckResult::Match { .. } | CheckResult::NoBaseline { .. })) {
        manager.save_reference_if_missing(&module, identity.func_name, detail, actual);
    }
    passed
}

/// Handle a `CheckResult` — return true on pass, panic on fail.
fn handle_check_result(result: &Result<CheckResult, zensim_regress::RegressError>) -> bool {
    match result {
        Ok(CheckResult::Match { .. }) | Ok(CheckResult::WithinTolerance { .. }) => true,
        Ok(CheckResult::NoBaseline { .. }) if create_baselines_mode() => true,
        Ok(CheckResult::NoBaseline { .. }) => {
            panic!("No baseline. Run with CREATE_BASELINES=1 to create the initial baseline.");
        }
        Ok(result @ CheckResult::Failed { .. }) => {
            panic!("{result}");
        }
        Ok(other) => {
            panic!("unexpected check result: {other:?}");
        }
        Err(e) => {
            panic!("comparison error: {e}");
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum IoTestEnum {
    ByteArray(Vec<u8>),
    OutputBuffer,
    Url(String),
}

/// Source cache directory at workspace root `.image-cache/sources/`.
fn source_cache_dir() -> PathBuf {
    let workspace_root =
        Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("CARGO_MANIFEST_DIR has no parent");
    let dir = workspace_root.join(".image-cache/sources");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Decoded 32-bit RGBA PNG image (test helper backed by Pure safe-Rust `zenpng`).
pub struct DecodedPngRgba32 {
    pub width: usize,
    pub height: usize,
    pub buffer: Vec<rgb::RGBA8>,
}

/// Decode a PNG byte buffer into 8-bit RGBA pixels via Pure safe-Rust `zenpng`.
pub fn decode_png_rgba32(bytes: &[u8]) -> DecodedPngRgba32 {
    let img = zenpng::decode_rgba8(bytes).expect("zenpng::decode_rgba8");
    let width = img.width() as usize;
    let height = img.height() as usize;
    let bytes = img.as_view().to_contiguous_bytes().expect("contiguous RGBA8 bytes");
    let buf: Vec<rgb::RGBA8> = bytemuck::cast_slice(&bytes).to_vec();
    DecodedPngRgba32 { width, height, buffer: buf }
}

/// Convert a URL to a relative cache path by stripping scheme and host.
///
/// `"https://s3.amazonaws.com/bucket/test_inputs/photo.jpg"`
/// → `"bucket/test_inputs/photo.jpg"`
fn url_to_cache_path(url: &str) -> PathBuf {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let after_host = after_scheme.split_once('/').map(|(_, p)| p).unwrap_or(after_scheme);
    PathBuf::from(after_host)
}

/// Fetch URL bytes with local caching and retry.
///
/// Caches downloaded files in `.image-cache/sources/` at the workspace root,
/// using the URL path as the cache key. Subsequent calls with the same URL
/// return the cached bytes without making a network request.
///
/// The cache entry is published with a temp-file + rename, because nextest runs
/// tests in parallel processes and several tests share one source URL. A plain
/// `fs::write` truncates the destination and then fills it, so a racing reader
/// could observe a zero-filled or half-written file and fail with
/// `NoEnabledDecoderFound: file starting in [0, 0, 0, ...]`. `fs::rename`
/// replaces atomically on both POSIX and Windows, so a reader sees either the
/// old entry or the complete new one, never a partial one.
pub fn get_url_bytes_with_retry(url: &str) -> Result<Vec<u8>, FlowError> {
    let cache_dir = source_cache_dir();
    let rel_path = url_to_cache_path(url);
    let full_path = cache_dir.join(&rel_path);

    // Treat an empty cache entry as absent: an interrupted run (or an older
    // non-atomic write) can leave a zero-length file behind, and handing those
    // bytes back would fail the test forever on that machine.
    if let Ok(bytes) = std::fs::read(&full_path)
        && !bytes.is_empty()
    {
        return Ok(bytes);
    }

    // Download with retry
    let bytes = fetch_url_with_retry(url)?;

    if let Some(parent) = full_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    write_cache_entry_atomically(&full_path, &bytes);

    Ok(bytes)
}

/// Publish `bytes` at `full_path` via a uniquely-named sibling temp file plus a
/// rename, so concurrent readers never see a partially-written cache entry.
/// Cache population is best-effort: a failure here only costs a re-download.
fn write_cache_entry_atomically(full_path: &Path, bytes: &[u8]) {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
    let temp_path = full_path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    if std::fs::write(&temp_path, bytes).is_err() {
        let _ = std::fs::remove_file(&temp_path);
        return;
    }
    if std::fs::rename(&temp_path, full_path).is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
}

/// Internal: download URL bytes with exponential backoff retry.
fn fetch_url_with_retry(url: &str) -> Result<Vec<u8>, FlowError> {
    let mut retry_count = 3;
    let mut retry_wait = 100;
    loop {
        match ::imageflow_http_helpers::fetch_bytes(url)
            .map_err(|e| nerror!(ErrorKind::FetchError, "{}: {}", url, e))
        {
            Err(e) => {
                if retry_count > 0 {
                    retry_count -= 1;
                    std::thread::sleep(Duration::from_millis(retry_wait));
                    retry_wait *= 5;
                } else {
                    return Err(e);
                }
            }
            Ok(bytes) => {
                return Ok(bytes);
            }
        }
    }
}

pub struct IoTestTranslator;
impl IoTestTranslator {
    pub fn add(&self, c: &mut Context, io_id: i32, io_enum: IoTestEnum) -> Result<(), FlowError> {
        match io_enum {
            IoTestEnum::ByteArray(vec) => {
                c.add_copied_input_buffer(io_id, &vec).map_err(|e| e.at(here!()))
            }
            IoTestEnum::Url(url) => {
                let bytes = get_url_bytes_with_retry(&url).map_err(|e| e.at(here!()))?;
                c.add_input_vector(io_id, bytes).map_err(|e| e.at(here!()))
            }

            IoTestEnum::OutputBuffer => c.add_output_buffer(io_id).map_err(|e| e.at(here!())),
        }
    }
}

pub fn build_steps(
    context: &mut Context,
    steps: &[s::Node],
    io: Vec<IoTestEnum>,
    security: Option<imageflow_types::ExecutionSecurity>,
    debug: bool,
) -> Result<ResponsePayload, FlowError> {
    build_framewise(context, s::Framewise::Steps(steps.to_vec()), io, security, debug)
        .map_err(|e| e.at(here!()))
}

pub fn build_framewise(
    context: &mut Context,
    framewise: s::Framewise,
    io: Vec<IoTestEnum>,
    security: Option<imageflow_types::ExecutionSecurity>,
    debug: bool,
) -> Result<ResponsePayload, FlowError> {
    test_init();
    for (ix, val) in io.into_iter().enumerate() {
        IoTestTranslator {}.add(context, ix as i32, val)?;
    }
    let build = s::Execute001 {
        job_options: None,
        security,
        graph_recording: default_graph_recording(debug),
        framewise,
    };
    if debug {
        println!("{}", serde_json::to_string_pretty(&build).unwrap());
    }

    context.execute_1(build)
}

/// Executes the given steps (adding a frame buffer container to the end of them).
/// Returns the width and height of the resulting frame.
/// Steps must be open-ended - they cannot be terminated with an encoder.
pub fn get_result_dimensions(steps: &[s::Node], io: Vec<IoTestEnum>, debug: bool) -> (u32, u32) {
    let capture_id = 0;
    let mut steps = steps.to_vec();
    steps.push(s::Node::CaptureBitmapKey { capture_id });

    let mut context = Context::create().unwrap();

    let result = build_steps(&mut context, &steps, io, None, debug).unwrap();

    let bitmap_key = context
        .get_captured_bitmap_key(capture_id)
        .unwrap_or_else(|| panic!("execution failed: {:?}", result));
    let bitmaps = context.borrow_bitmaps().unwrap();
    let bm = bitmaps.try_borrow_mut(bitmap_key).unwrap();
    let (w, h) = bm.size();
    (w as u32, h as u32)
}

/// Just validates that no errors are thrown during job execution
pub fn smoke_test(
    input: Option<IoTestEnum>,
    output: Option<IoTestEnum>,
    security: Option<imageflow_types::ExecutionSecurity>,
    debug: bool,
    steps: Vec<s::Node>,
) -> Result<s::ResponsePayload, imageflow_core::FlowError> {
    let mut io_list = Vec::new();
    if let Some(input) = input {
        io_list.push(input);
    }
    if let Some(output) = output {
        io_list.push(output);
    }
    let mut context = Context::create().unwrap();
    build_steps(&mut context, &steps, io_list, security, debug)
}

/// Checksum encoded bytes using seahash + file extension.
pub fn checksum_bytes(bytes: &[u8]) -> String {
    let h = seahash::hash(bytes);
    format!("sea:{h:016x}.{}", file_extension_for_bytes(bytes))
}

pub fn file_extension_for_bytes(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]) {
        "png"
    } else if bytes.starts_with(b"GIF8") {
        "gif"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "jpg"
    } else if bytes.starts_with(b"RIFF") && bytes.len() >= 12 && bytes[8..12].starts_with(b"WEBP") {
        "webp"
    } else {
        "unknown"
    }
}

/// Checksum bitmap pixels using seahash with dimensions baked in.
///
/// Iterates scanlines to exclude stride padding. Dimensions are prepended
/// to avoid collisions between differently-shaped images. 4bpp RGBA rows are
/// hashed in BGRA byte order so historical `visual_check_bitmap!` baselines
/// remain bit-identical across the internal BGRA→RGBA storage migration.
pub fn checksum_bitmap(bitmap: &Bitmap) -> String {
    let w = bitmap.w();
    let h = bitmap.h();
    let bpp = bitmap.bytes_per_pixel();

    let mut buf = Vec::with_capacity(8 + (w as usize * h as usize * bpp));
    buf.extend_from_slice(&w.to_le_bytes());
    buf.extend_from_slice(&h.to_le_bytes());
    for row in bitmap.rows() {
        if bpp == 4 {
            for px in row.as_chunks::<4>().0 {
                buf.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        } else {
            buf.extend_from_slice(row);
        }
    }

    let hash = seahash::hash(&buf);
    format!("sea:{hash:016x}")
}

pub fn decode_image(c: &mut Context, io_id: i32) -> BitmapKey {
    try_decode_image(c, io_id).expect("decode_image failed")
}

/// Decode an input image, returning None on failure instead of panicking.
fn try_decode_image(c: &mut Context, io_id: i32) -> Option<BitmapKey> {
    let capture_id = 0;
    let result = c.execute_1(s::Execute001 {
        job_options: None,
        graph_recording: None,
        security: None,
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id, commands: None },
            s::Node::CaptureBitmapKey { capture_id },
        ]),
    });

    result.ok()?;
    c.get_captured_bitmap_key(capture_id)
}

pub fn decode_input(c: &mut Context, input: IoTestEnum) -> BitmapKey {
    let capture_id = 0;

    let _result = build_steps(
        c,
        &[s::Node::Decode { io_id: 0, commands: None }, s::Node::CaptureBitmapKey { capture_id }],
        vec![input],
        None,
        false,
    )
    .unwrap();

    c.get_captured_bitmap_key(capture_id).unwrap()
}

#[derive(Debug, Copy, Clone, PartialEq)]
pub enum Similarity {
    AllowOffByOneBytesCount(i64),
    AllowOffByOneBytesRatio(f32),
    /// Maximum allowed zdsim (zen dissimilarity, 0-1 scale).
    /// 0.0 = exact match, higher = more different.
    /// Mirrors DSSIM semantics: drop-in replacement for AllowDssimMatch.
    /// zdsim = (100 - zensim_score) / 100.
    MaxZdsim(f64),
}

impl Similarity {
    /// Convert to a `Tolerance` for `.checksums` files and pixel comparison.
    pub fn to_tolerance_spec(self) -> Tolerance {
        match self {
            Similarity::AllowOffByOneBytesCount(n) => {
                if n == 0 {
                    Tolerance::exact()
                } else {
                    // Can't convert absolute byte count to pixel fraction without
                    // knowing image size; use 1% as a reasonable upper bound.
                    Tolerance {
                        max_delta: 1,
                        min_similarity: 99.0,
                        max_pixels_different: 0.01,
                        ..Tolerance::exact()
                    }
                }
            }
            Similarity::AllowOffByOneBytesRatio(ratio) => Tolerance {
                max_delta: 1,
                min_similarity: 99.0,
                max_pixels_different: ratio as f64,
                ..Tolerance::exact()
            },
            Similarity::MaxZdsim(max_zdsim) => {
                assert!(
                    max_zdsim < 1.0,
                    "MaxZdsim({max_zdsim}) is >= 1.0 — this disables similarity checking entirely. \
                     Use a meaningful threshold or restructure the test."
                );
                if max_zdsim <= 0.0 {
                    Tolerance::exact()
                } else {
                    // Perceptual metric only — no per-pixel delta constraints.
                    // zdsim is a perceptual dissimilarity score; converting it to
                    // byte-level deltas would corrupt the original intent.
                    let min_similarity = (100.0 * (1.0 - max_zdsim)).max(0.0);
                    Tolerance {
                        max_delta: 255,
                        min_similarity,
                        max_pixels_different: 1.0,
                        ..Tolerance::exact()
                    }
                }
            }
        }
    }

    /// Convert to a `RegressionTolerance` for direct bitmap comparison.
    fn to_regression_tolerance_for_comparison(
        self,
    ) -> zensim_regress::testing::RegressionTolerance {
        let spec = self.to_tolerance_spec();
        spec.to_regression_tolerance(zensim_regress::arch::detect_arch_tag())
    }
}

#[derive(Clone)]
pub struct Constraints {
    /// If `None`, skip pixel similarity comparison (file-size-only test).
    pub similarity: Option<Similarity>,
    pub max_file_size: Option<usize>,
}

/// Compare two RGBA bitmaps using zensim-regress.
///
/// Returns `(passed, zdsim)` — the pass/fail result and the measured zdsim
/// dissimilarity (0 = identical, higher = worse).
///
/// Prints the regression report to stderr. On failure, saves a comparison
/// diff PNG to `.image-cache/diffs/`. On failure with `do_panic`, panics.
fn compare_bitmaps_zensim(
    actual: &Bitmap,
    expected: &Bitmap,
    tolerance: &zensim_regress::testing::RegressionTolerance,
    diff_name: &str,
    do_panic: bool,
) -> (bool, f64) {
    use zensim::{PixelFormat, StridedBytes, Zensim, ZensimProfile};
    use zensim_regress::testing::check_regression;

    let (aw, ah) = (actual.w() as usize, actual.h() as usize);
    let (ew, eh) = (expected.w() as usize, expected.h() as usize);
    assert_eq!(
        (aw, ah),
        (ew, eh),
        "bitmap dimensions differ: actual {aw}x{ah} vs expected {ew}x{eh}"
    );

    let (actual_slice, actual_stride) = actual.as_strided();
    let (expected_slice, expected_stride) = expected.as_strided();

    let actual_img =
        StridedBytes::try_new(actual_slice, aw, ah, actual_stride, PixelFormat::Srgb8Rgba)
            .expect("actual bitmap: invalid for zensim");
    let expected_img =
        StridedBytes::try_new(expected_slice, ew, eh, expected_stride, PixelFormat::Srgb8Rgba)
            .expect("expected bitmap: invalid for zensim");

    let z = Zensim::new(ZensimProfile::latest());
    let report = check_regression(&z, &expected_img, &actual_img, tolerance)
        .expect("zensim comparison failed");

    let zdsim = zensim::score_to_dissimilarity(report.score());

    // Compute ideal diff amplification: min(10, 255/max_diff_pixel)
    let max_delta = *report.max_channel_delta().iter().max().unwrap_or(&0);
    let amplification = zensim_regress::report::ideal_amplification(max_delta);

    if !report.passed() {
        let msg = format!("{report}");
        eprintln!("{msg}");

        // Always save diff image on failure for debugging
        save_diff_image(expected, actual, aw as u32, ah as u32, diff_name, amplification);

        if do_panic {
            panic!("{msg}");
        }
    } else if report.pixels_differing() > 0 {
        // Print informational report even on pass when pixels differ
        eprintln!("{report}");
        // Save diff image for accepted tests too (for CI reports)
        save_diff_image(expected, actual, aw as u32, ah as u32, diff_name, amplification);
    }
    (report.passed(), zdsim)
}

/// Convert a strided RGBA Bitmap to packed RGBA bytes.
fn bitmap_to_rgba_bytes(bm: &Bitmap, w: u32, h: u32) -> Vec<u8> {
    let row_bytes = (w as usize) * 4;
    let mut rgba = Vec::with_capacity(row_bytes * (h as usize));
    for row in bm.rows() {
        rgba.extend_from_slice(&row[..row_bytes]);
    }
    rgba
}

/// Save a 3-panel comparison PNG (Expected | Actual | Diff) to the diffs directory.
///
/// Amplification is `min(10, 255/max_diff_pixel)` so diffs are always visible
/// without clipping.
///
/// Returns the path to the saved PNG, or None if saving failed.
fn save_diff_image(
    expected: &Bitmap,
    actual: &Bitmap,
    w: u32,
    h: u32,
    diff_name: &str,
    amplification: u8,
) -> Option<PathBuf> {
    let diffs_dir = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.join(".image-cache/diffs");
    std::fs::create_dir_all(&diffs_dir).ok()?;

    let sanitized = diff_name.replace(|c: char| !c.is_alphanumeric() && c != '-' && c != '_', "_");
    let path = diffs_dir.join(format!("{sanitized}.png"));

    let exp_rgba = bitmap_to_rgba_bytes(expected, w, h);
    let act_rgba = bitmap_to_rgba_bytes(actual, w, h);
    zensim_regress::display::save_comparison_png(
        &exp_rgba,
        &act_rgba,
        w,
        h,
        amplification,
        Some(600),
        &path,
    );
    eprintln!("Saved comparison diff to {} (amplification: {amplification}x)", path.display());

    // Also show sixel if requested
    if std::env::var("SIXEL_DIFF").is_ok_and(|v| v == "1") {
        let _ = std::io::stderr().flush();
        zensim_regress::display::print_comparison_raw(
            &exp_rgba,
            &act_rgba,
            w,
            h,
            amplification,
            Some(600),
        );
    }

    Some(path)
}

/// Direct bitmap comparison of encoded bytes against a pre-decoded expected image.
///
/// Used by `compare_encoded_to_source` in `encoders.rs` for live comparison
/// without `.checksums` files.
pub fn compare_with(
    expected_context: Box<Context>,
    expected_bitmap_key: BitmapKey,
    actual_bytes: &[u8],
    require: Constraints,
    do_panic: bool,
) -> bool {
    test_init();
    // Check file size
    if let Some(max) = require.max_file_size
        && actual_bytes.len() > max
    {
        let message = format!("Encoded size ({}) exceeds limit ({max})", actual_bytes.len());
        if do_panic {
            panic!("{}", &message);
        } else {
            eprintln!("{}", message);
            return false;
        }
    }

    let Some(similarity) = require.similarity else {
        return true; // file-size-only test, no pixel comparison
    };
    let tolerance = similarity.to_regression_tolerance_for_comparison();

    let mut image_context = Context::create().unwrap();
    image_context.add_copied_input_buffer(0, actual_bytes).unwrap();
    let actual_bitmap_key = decode_image(&mut image_context, 0);

    let actual_bitmaps = image_context.borrow_bitmaps().map_err(|e| e.at(here!())).unwrap();
    let actual_bm =
        actual_bitmaps.try_borrow(actual_bitmap_key).map_err(|e| e.at(here!())).unwrap();

    let expected_bitmaps = expected_context.borrow_bitmaps().map_err(|e| e.at(here!())).unwrap();
    let expected_bm =
        expected_bitmaps.try_borrow(expected_bitmap_key).map_err(|e| e.at(here!())).unwrap();

    let (passed, _zdsim) =
        compare_bitmaps_zensim(&actual_bm, &expected_bm, &tolerance, "compare_with", do_panic);
    passed
}

/// Check a bitmap result against known baselines via `ChecksumManagerV2`.
///
/// Lower-level than `compare_bitmap` — for tests with custom pipeline setup.
/// Hashes the BGRA bitmap, wraps it as `StridedBytes`, and delegates to
/// `global_manager().check_hash_with_image()`.
pub fn check_visual_bitmap(
    identity: &TestIdentity,
    detail: &str,
    context: &Context,
    bitmap_key: BitmapKey,
    tolerance: &Tolerance,
) -> bool {
    test_init();
    let bitmaps = context.borrow_bitmaps().map_err(|e| e.at(here!())).unwrap();
    let mut bm = bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.at(here!())).unwrap();

    // Normalize alpha for bitmaps where alpha is not meaningful (e.g., JPEG output).
    // Without this, the alpha channel contains platform-dependent values — some SIMD
    // paths in mozjpeg write 0xFF, others leave the zero-initialized canvas value.
    // Normalizing to 255 makes checksums deterministic across platforms.
    bm.normalize_unused_alpha().unwrap();

    let hash = checksum_bitmap(&bm);
    let w = bm.w() as usize;
    let h = bm.h() as usize;
    let (slice, stride) = bm.as_strided();

    let actual_img =
        zensim::StridedBytes::try_new(slice, w, h, stride, zensim::PixelFormat::Srgb8Rgba)
            .expect("RGBA bitmap invalid for zensim");

    check_against_baselines(global_manager(), identity, detail, &hash, &actual_img, tolerance)
}

/// Check encoded bytes against known baselines via `ChecksumManagerV2`.
///
/// Lower-level than `compare_encoded` — for tests with custom pipeline setup.
/// Hashes the raw encoded bytes, decodes to BGRA for pixel comparison,
/// and delegates to `global_manager().check_hash_with_image()`.
pub fn check_visual_bytes(
    identity: &TestIdentity,
    detail: &str,
    bytes: &[u8],
    tolerance: &Tolerance,
) -> bool {
    test_init();
    let hash = checksum_bytes(bytes);

    // Decode encoded output to BGRA bitmap for pixel comparison
    let mut ctx = Context::create().unwrap();
    ctx.add_copied_input_buffer(0, bytes).unwrap();
    let bitmap_key = decode_image(&mut ctx, 0);

    let bitmaps = ctx.borrow_bitmaps().map_err(|e| e.at(here!())).unwrap();
    let mut bm = bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.at(here!())).unwrap();
    bm.normalize_unused_alpha().unwrap();
    let w = bm.w() as usize;
    let h = bm.h() as usize;
    let (slice, stride) = bm.as_strided();

    let actual_img =
        zensim::StridedBytes::try_new(slice, w, h, stride, zensim::PixelFormat::Srgb8Rgba)
            .expect("RGBA bitmap invalid for zensim");

    check_against_baselines(global_manager(), identity, detail, &hash, &actual_img, tolerance)
}

/// Test identity: (module_name, function_name) derived from test context.
///
/// Used by macros to pass structured names to `#[track_caller]` functions.
pub struct TestIdentity {
    pub module: &'static str,
    pub func_name: &'static str,
}

/// Run a visual comparison test with structured identity.
///
/// This is the primary `#[track_caller]` entry point that macros call.
/// It handles pipeline execution, output checksumming, and delegation
/// to `ChecksumManagerV2` for matching, comparison, and auto-accept.
#[track_caller]
pub fn compare_encoded(
    input: Option<IoTestEnum>,
    identity: &TestIdentity,
    detail: &str,
    _source_url: Option<&str>,
    require: Constraints,
    steps: Vec<s::Node>,
) -> bool {
    let mut io_vec = Vec::new();
    if let Some(i) = input {
        io_vec.push(i);
    }
    io_vec.push(IoTestEnum::OutputBuffer);
    let output_io_id = (io_vec.len() - 1) as i32;

    let mut context = Context::create().unwrap();
    let _ = build_framewise(
        &mut context,
        imageflow_types::Framewise::Steps(steps),
        io_vec,
        None,
        false,
    )
    .unwrap();

    let bytes = context.take_output_buffer(output_io_id).unwrap();

    // Check file size
    if let Some(max) = require.max_file_size {
        assert!(bytes.len() <= max, "Encoded size ({}) exceeds limit ({max})", bytes.len());
    }

    let similarity = require.similarity.expect("compare_encoded requires a similarity threshold");
    let tol_spec = similarity.to_tolerance_spec();
    check_visual_bytes(identity, detail, &bytes, &tol_spec)
}

/// Run a bitmap comparison test with structured identity.
///
/// This is the `#[track_caller]` function backing `visual_check_bitmap!`.
#[track_caller]
pub fn compare_bitmap(
    inputs: Vec<IoTestEnum>,
    identity: &TestIdentity,
    detail: &str,
    _source_url: Option<&str>,
    mut steps: Vec<s::Node>,
    tolerance: &Tolerance,
) -> bool {
    let capture_id = 0;
    let mut context = Context::create().unwrap();
    steps.push(s::Node::CaptureBitmapKey { capture_id });

    let response = build_steps(&mut context, &steps, inputs, None, false).unwrap();

    let bitmap_key = context
        .get_captured_bitmap_key(capture_id)
        .unwrap_or_else(|| panic!("execution failed {:?}", response));

    check_visual_bitmap(identity, detail, &context, bitmap_key, tolerance)
}

pub fn default_graph_recording(debug: bool) -> Option<imageflow_types::Build001GraphRecording> {
    if debug {
        Some(s::Build001GraphRecording::debug_defaults())
    } else {
        None
    }
}

mod baseline_check_tests {
    use super::*;
    use std::panic::AssertUnwindSafe;

    const IDENTITY: TestIdentity = TestIdentity { module: "harness", func_name: "visual_check" };
    fn solid_rgba(r: u8, g: u8, b: u8, a: u8) -> [u8; 16 * 16 * 4] {
        let mut buf = [0u8; 16 * 16 * 4];
        for px in buf.as_chunks_mut::<4>().0 {
            *px = [r, g, b, a];
        }
        buf
    }

    /// A manager with one baseline for `baseline_hash` and no reference images or remote storage.
    fn manager_with_baseline(test: &str, baseline_hash: &str) -> (ChecksumManager, PathBuf) {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("baseline_check_tests").join(test);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let manager = ChecksumManager::with_modes(&dir, false);
        manager
            .accept(
                IDENTITY.module,
                IDENTITY.func_name,
                "",
                baseline_hash,
                None,
                None,
                None,
                "test",
            )
            .unwrap();
        (manager, dir)
    }

    fn check_pixels(
        manager: &ChecksumManager,
        hash: &str,
        pixels: &[u8; 16 * 16 * 4],
        tolerance: &Tolerance,
    ) -> std::thread::Result<bool> {
        let actual =
            zensim::StridedBytes::try_new(pixels, 16, 16, 16 * 4, zensim::PixelFormat::Srgb8Rgba)
                .unwrap();
        panic::catch_unwind(AssertUnwindSafe(|| {
            check_against_baselines(manager, &IDENTITY, "", hash, &actual, tolerance)
        }))
    }

    #[test]
    fn hash_mismatch_without_a_reference_fails_and_saves_nothing() {
        let (manager, dir) =
            manager_with_baseline("mismatch", &checksum_bytes(b"the accepted output"));
        let gray = solid_rgba(128, 128, 128, 255);
        assert!(check_pixels(
            &manager,
            &checksum_bytes(b"a different output"),
            &gray,
            &Tolerance::exact(),
        )
        .is_err());
        assert!(!dir.join("images").exists(), "a failing output became a reference");
    }

    #[test]
    fn hash_match_saves_the_local_reference() {
        let hash = checksum_bytes(b"the accepted output");
        let (manager, dir) = manager_with_baseline("match", &hash);
        let gray = solid_rgba(128, 128, 128, 255);
        assert!(check_pixels(&manager, &hash, &gray, &Tolerance::exact()).unwrap());
        assert!(dir.join("images").join(IDENTITY.module).join("visual_check.png").exists());
    }

    #[test]
    fn hash_mismatch_against_saved_reference_fails_without_overwriting() {
        let baseline_hash = checksum_bytes(b"the accepted output");
        let (manager, dir) = manager_with_baseline("mismatch_with_ref", &baseline_hash);
        let gray = solid_rgba(128, 128, 128, 255);
        let white = solid_rgba(255, 255, 255, 255);
        assert!(check_pixels(&manager, &baseline_hash, &gray, &Tolerance::exact()).unwrap());

        let ref_path = dir.join("images").join(IDENTITY.module).join("visual_check.png");
        let ref_bytes_before = std::fs::read(&ref_path).unwrap();

        let mismatch_hash = checksum_bytes(b"a wildly different output");
        assert!(check_pixels(&manager, &mismatch_hash, &white, &Tolerance::off_by_one()).is_err());
        assert_eq!(
            std::fs::read(&ref_path).unwrap(),
            ref_bytes_before,
            "a failing mismatch overwrote the reference image"
        );
    }

    #[test]
    fn within_tolerance_passes_without_overwriting_reference() {
        let baseline_hash = checksum_bytes(b"the accepted output");
        let (manager, dir) = manager_with_baseline("within_tol", &baseline_hash);
        let gray = solid_rgba(128, 128, 128, 255);
        let mut near_gray = gray;
        near_gray[0] = 129; // 1 channel of 1 pixel off by 1
        assert!(check_pixels(&manager, &baseline_hash, &gray, &Tolerance::exact()).unwrap());

        let ref_path = dir.join("images").join(IDENTITY.module).join("visual_check.png");
        let ref_bytes_before = std::fs::read(&ref_path).unwrap();

        let near_hash = checksum_bytes(b"off-by-one output");
        assert!(check_pixels(&manager, &near_hash, &near_gray, &Tolerance::off_by_one()).unwrap());
        assert_eq!(
            std::fs::read(&ref_path).unwrap(),
            ref_bytes_before,
            "a within-tolerance output overwrote the reference image"
        );
    }
}
