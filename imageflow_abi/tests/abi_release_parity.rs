//! Dynamically-linked C ABI side-by-side parity suite against pinned prior releases.
//!
//! Loads pinned `libimageflow.{so,dylib}` binaries from local NuGet cache or GitHub Releases
//! (verified by SHA-256) using `dlopen(..., RTLD_NOW | RTLD_LOCAL [| RTLD_DEEPBIND])`,
//! executes the full 4-layer `graph_corpus` side-by-side via `v1/execute` JSON over the C ABI,
//! decodes lossless PNG/GIF/JPEG/WebP outputs back to RGBA8 pixels, and reports & asserts
//! pixel parity against current `HEAD` (both `imageflow_core::Context` and current `cdylib`).

#![cfg(feature = "zen-codecs")]

#[path = "../../imageflow_core/tests/integration/graph_corpus.rs"]
mod graph_corpus;

use graph_corpus::{
    build_all_cases, compare_frames, decode_any_frames, CaseCategory, Fixtures, FrameDiff,
    GraphCase,
};
use imageflow_core::Context;

type ExecResult = Result<Vec<(i32, Vec<u8>)>, (i64, String)>;

fn run_case_via_head_core(case: &GraphCase) -> ExecResult {
    let fixtures = Fixtures::global();
    let mut ctx = Context::create().expect("Context::create");
    for &(io_id, fix) in &case.inputs {
        ctx.add_copied_input_buffer(io_id, fixtures.bytes(fix)).expect("add_copied_input_buffer");
    }
    for &out_id in &case.output_ids {
        ctx.add_output_buffer(out_id).expect("add_output_buffer");
    }
    let json = case.execute_request_json();
    let (resp, res) = ctx.message("v1/execute", &json);
    if res.is_err() || resp.status_code != 200 {
        return Err((resp.status_code, String::from_utf8_lossy(&resp.response_json).into_owned()));
    }
    let mut outputs = Vec::with_capacity(case.output_ids.len());
    for &out_id in &case.output_ids {
        let bytes = ctx
            .take_output_buffer(out_id)
            .map_err(|e| (500, format!("take_output_buffer({out_id}): {e}")))?;
        outputs.push((out_id, bytes));
    }
    Ok(outputs)
}

#[cfg(all(unix, not(target_env = "musl")))]
mod dyn_abi {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::ptr;

    const LIFETIME_OUTLIVES_FUNCTION_CALL: u32 = 0;

    type FnAbiVer = unsafe extern "C" fn() -> u32;
    type FnContextCreate = unsafe extern "C" fn(u32, u32) -> *mut c_void;
    type FnContextDestroy = unsafe extern "C" fn(*mut c_void);
    type FnContextHasError = unsafe extern "C" fn(*mut c_void) -> bool;
    type FnContextErrorHttpCode = unsafe extern "C" fn(*mut c_void) -> i32;
    type FnContextErrorWrite =
        unsafe extern "C" fn(*mut c_void, *mut c_char, usize, *mut usize) -> bool;
    type FnAddInputBuffer = unsafe extern "C" fn(*mut c_void, i32, *const u8, usize, u32) -> bool;
    type FnAddOutputBuffer = unsafe extern "C" fn(*mut c_void, i32) -> bool;
    type FnGetOutputBuffer =
        unsafe extern "C" fn(*mut c_void, i32, *mut *const u8, *mut usize) -> bool;
    type FnSendJson =
        unsafe extern "C" fn(*mut c_void, *const c_char, *const u8, usize) -> *const c_void;
    type FnJsonResponseRead = unsafe extern "C" fn(
        *mut c_void,
        *const c_void,
        *mut i64,
        *mut *const u8,
        *mut usize,
    ) -> bool;
    type FnJsonResponseDestroy = unsafe extern "C" fn(*mut c_void, *mut c_void) -> bool;

    pub struct DynImageflow {
        handle: *mut c_void,
        pub label: String,
        pub abi_major: u32,
        pub abi_minor: u32,
        context_create: FnContextCreate,
        context_destroy: FnContextDestroy,
        context_has_error: FnContextHasError,
        context_error_http_code: FnContextErrorHttpCode,
        context_error_write: FnContextErrorWrite,
        add_input_buffer: FnAddInputBuffer,
        add_output_buffer: FnAddOutputBuffer,
        get_output_buffer: FnGetOutputBuffer,
        send_json: FnSendJson,
        json_response_read: FnJsonResponseRead,
        json_response_destroy: FnJsonResponseDestroy,
    }

    struct ContextGuard<'a> {
        abi: &'a DynImageflow,
        ptr: *mut c_void,
    }

    impl Drop for ContextGuard<'_> {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                unsafe { (self.abi.context_destroy)(self.ptr) };
            }
        }
    }

    unsafe fn resolve_sym<T: Copy>(handle: *mut c_void, name: &str) -> Result<T, String> {
        let cname = CString::new(name).map_err(|e| e.to_string())?;
        // Clear any prior dlerror before calling dlsym
        let _ = unsafe { libc::dlerror() };
        let sym = unsafe { libc::dlsym(handle, cname.as_ptr()) };
        if sym.is_null() {
            let err = unsafe { libc::dlerror() };
            let msg = if err.is_null() {
                "symbol not found".to_owned()
            } else {
                unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned()
            };
            return Err(format!("dlsym({name}) failed: {msg}"));
        }
        assert_eq!(std::mem::size_of::<T>(), std::mem::size_of::<*mut c_void>());
        Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&sym) })
    }

    impl DynImageflow {
        pub fn load(path: &Path, label: &str) -> Result<Self, String> {
            let cpath = CString::new(
                path.to_str().ok_or_else(|| format!("non-UTF-8 library path: {path:?}"))?,
            )
            .map_err(|e| e.to_string())?;

            #[allow(unused_mut)]
            let mut flags = libc::RTLD_NOW | libc::RTLD_LOCAL;
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            {
                let sanitizer_active = std::env::var_os("ASAN_OPTIONS").is_some()
                    || std::env::var_os("LSAN_OPTIONS").is_some();
                if !sanitizer_active {
                    flags |= libc::RTLD_DEEPBIND;
                }
            }

            let handle = unsafe { libc::dlopen(cpath.as_ptr(), flags) };
            if handle.is_null() {
                let err = unsafe { libc::dlerror() };
                let msg = if err.is_null() {
                    "unknown dlopen error".to_owned()
                } else {
                    unsafe { CStr::from_ptr(err) }.to_string_lossy().into_owned()
                };
                return Err(format!("dlopen({}) failed: {msg}", path.display()));
            }

            let res = (|| -> Result<Self, String> {
                let ver_major: FnAbiVer =
                    unsafe { resolve_sym(handle, "imageflow_abi_version_major") }?;
                let ver_minor: FnAbiVer =
                    unsafe { resolve_sym(handle, "imageflow_abi_version_minor") }?;
                let abi_major = unsafe { ver_major() };
                let abi_minor = unsafe { ver_minor() };
                Ok(Self {
                    handle,
                    label: label.to_owned(),
                    abi_major,
                    abi_minor,
                    context_create: unsafe { resolve_sym(handle, "imageflow_context_create") }?,
                    context_destroy: unsafe { resolve_sym(handle, "imageflow_context_destroy") }?,
                    context_has_error: unsafe {
                        resolve_sym(handle, "imageflow_context_has_error")
                    }?,
                    context_error_http_code: unsafe {
                        resolve_sym(handle, "imageflow_context_error_as_http_code")
                    }?,
                    context_error_write: unsafe {
                        resolve_sym(handle, "imageflow_context_error_write_to_buffer")
                    }?,
                    add_input_buffer: unsafe {
                        resolve_sym(handle, "imageflow_context_add_input_buffer")
                    }?,
                    add_output_buffer: unsafe {
                        resolve_sym(handle, "imageflow_context_add_output_buffer")
                    }?,
                    get_output_buffer: unsafe {
                        resolve_sym(handle, "imageflow_context_get_output_buffer_by_id")
                    }?,
                    send_json: unsafe { resolve_sym(handle, "imageflow_context_send_json") }?,
                    json_response_read: unsafe {
                        resolve_sym(handle, "imageflow_json_response_read")
                    }?,
                    json_response_destroy: unsafe {
                        resolve_sym(handle, "imageflow_json_response_destroy")
                    }?,
                })
            })();

            if res.is_err() {
                unsafe { libc::dlclose(handle) };
            }
            res
        }

        fn read_context_error(&self, ctx: *mut c_void) -> (i64, String) {
            let http = i64::from(unsafe { (self.context_error_http_code)(ctx) });
            let mut buf = vec![0u8; 4096];
            let mut written: usize = 0;
            let ok = unsafe {
                (self.context_error_write)(
                    ctx,
                    buf.as_mut_ptr().cast::<c_char>(),
                    buf.len(),
                    &mut written,
                )
            };
            let msg = if ok && written > 0 {
                let len = written.min(buf.len());
                String::from_utf8_lossy(&buf[..len]).trim_end_matches('\0').to_owned()
            } else {
                "context error (no message)".to_owned()
            };
            (if http > 0 { http } else { 500 }, msg)
        }

        pub fn execute_case(&self, case: &GraphCase) -> ExecResult {
            let fixtures = Fixtures::global();
            let raw_ctx = unsafe { (self.context_create)(self.abi_major, self.abi_minor) };
            if raw_ctx.is_null() {
                return Err((
                    500,
                    format!(
                        "{}: imageflow_context_create({}, {}) returned null",
                        self.label, self.abi_major, self.abi_minor
                    ),
                ));
            }
            let ctx = ContextGuard { abi: self, ptr: raw_ctx };

            for &(io_id, fix) in &case.inputs {
                let bytes = fixtures.bytes(fix);
                let ok = unsafe {
                    (self.add_input_buffer)(
                        ctx.ptr,
                        io_id,
                        bytes.as_ptr(),
                        bytes.len(),
                        LIFETIME_OUTLIVES_FUNCTION_CALL,
                    )
                };
                if !ok {
                    return Err(self.read_context_error(ctx.ptr));
                }
            }

            for &out_id in &case.output_ids {
                let ok = unsafe { (self.add_output_buffer)(ctx.ptr, out_id) };
                if !ok {
                    return Err(self.read_context_error(ctx.ptr));
                }
            }

            let method = CString::new("v1/execute").expect("static method");
            let json = case.execute_request_json();
            let resp =
                unsafe { (self.send_json)(ctx.ptr, method.as_ptr(), json.as_ptr(), json.len()) };
            if resp.is_null() {
                return Err(self.read_context_error(ctx.ptr));
            }

            let mut status: i64 = 0;
            let mut body_ptr: *const u8 = ptr::null();
            let mut body_len: usize = 0;
            let read_ok = unsafe {
                (self.json_response_read)(ctx.ptr, resp, &mut status, &mut body_ptr, &mut body_len)
            };
            let body_str = if read_ok && !body_ptr.is_null() && body_len > 0 {
                let slice = unsafe { std::slice::from_raw_parts(body_ptr, body_len) };
                String::from_utf8_lossy(slice).into_owned()
            } else {
                String::new()
            };
            unsafe { (self.json_response_destroy)(ctx.ptr, resp as *mut c_void) };

            if !read_ok || status != 200 || unsafe { (self.context_has_error)(ctx.ptr) } {
                let err_code = if status != 0 && status != 200 {
                    status
                } else {
                    self.read_context_error(ctx.ptr).0
                };
                return Err((err_code, body_str));
            }

            let mut outputs = Vec::with_capacity(case.output_ids.len());
            for &out_id in &case.output_ids {
                let mut out_ptr: *const u8 = ptr::null();
                let mut out_len: usize = 0;
                let ok = unsafe {
                    (self.get_output_buffer)(ctx.ptr, out_id, &mut out_ptr, &mut out_len)
                };
                if !ok || out_ptr.is_null() {
                    return Err(self.read_context_error(ctx.ptr));
                }
                let bytes = unsafe { std::slice::from_raw_parts(out_ptr, out_len) }.to_vec();
                outputs.push((out_id, bytes));
            }
            Ok(outputs)
        }
    }

    impl Drop for DynImageflow {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                unsafe { libc::dlclose(self.handle) };
            }
        }
    }

    // ========================================================================
    // Pinned prior release resolver (NuGet cache -> persistent cache -> GH Release)
    // ========================================================================

    pub struct PinnedRelease {
        pub tag: &'static str,
        pub nuget_ver: &'static str,
        pub env_override: &'static str,
        pub expected_abi_major: u32,
        pub expected_abi_minor: u32,
        pub url: &'static str,
        pub archive_sha256: &'static str,
        pub lib_sha256: Option<&'static str>,
        pub rid: &'static str,
        pub lib_filename: &'static str,
    }

    pub fn pinned_v2_3_1_rc01() -> Option<PinnedRelease> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            Some(PinnedRelease {
                tag: "v2.3.1-rc01",
                nuget_ver: "2.3.1-rc01",
                env_override: "IMAGEFLOW_ABI_BASELINE_V2_3_1",
                expected_abi_major: 3,
                expected_abi_minor: 2,
                url: "https://github.com/imazen/imageflow/releases/download/v2.3.1-rc01/imageflow-v2.3.1-rc01-0635e386-linux-x64.tar.gz",
                archive_sha256: "882910c6c9602e42365dcf1c2c412cb5d0ced4703bf861217e5ef242a615bbb3",
                lib_sha256: Some("200771e6e111ffbc342654ecf786ea5253502f38a206a9c278b0d7e5c162cb97"),
                rid: "linux-x64",
                lib_filename: "libimageflow.so",
            })
        }
        #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
        {
            Some(PinnedRelease {
                tag: "v2.3.1-rc01",
                nuget_ver: "2.3.1-rc01",
                env_override: "IMAGEFLOW_ABI_BASELINE_V2_3_1",
                expected_abi_major: 3,
                expected_abi_minor: 2,
                url: "https://github.com/imazen/imageflow/releases/download/v2.3.1-rc01/imageflow-v2.3.1-rc01-0635e386-linux-arm64.tar.gz",
                archive_sha256: "35d80573c79638a6d1e04b8b2d15057c31a70dd8d86ecc8ba05a6b631953dc69",
                lib_sha256: None,
                rid: "linux-arm64",
                lib_filename: "libimageflow.so",
            })
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            Some(PinnedRelease {
                tag: "v2.3.1-rc01",
                nuget_ver: "2.3.1-rc01",
                env_override: "IMAGEFLOW_ABI_BASELINE_V2_3_1",
                expected_abi_major: 3,
                expected_abi_minor: 2,
                url: "https://github.com/imazen/imageflow/releases/download/v2.3.1-rc01/imageflow-v2.3.1-rc01-0635e386-osx-arm64.tar.gz",
                archive_sha256: "55285ac9620d575ee85627b5fa0147c22b58cf8a7966fca921af5e2c71460221",
                lib_sha256: None,
                rid: "osx-arm64",
                lib_filename: "libimageflow.dylib",
            })
        }
        #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
        {
            Some(PinnedRelease {
                tag: "v2.3.1-rc01",
                nuget_ver: "2.3.1-rc01",
                env_override: "IMAGEFLOW_ABI_BASELINE_V2_3_1",
                expected_abi_major: 3,
                expected_abi_minor: 2,
                url: "https://github.com/imazen/imageflow/releases/download/v2.3.1-rc01/imageflow-v2.3.1-rc01-0635e386-osx-x86_64.tar.gz",
                archive_sha256: "15501d6b1cb2ba080907399fd7471fec2fd517f452a13e8c3d905e11b1865d58",
                lib_sha256: None,
                rid: "osx-x64",
                lib_filename: "libimageflow.dylib",
            })
        }
        #[cfg(not(any(
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "x86_64"),
        )))]
        {
            None
        }
    }

    pub fn pinned_v2_2_0_rc01() -> Option<PinnedRelease> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            Some(PinnedRelease {
                tag: "v2.2.0-rc01",
                nuget_ver: "2.2.0-rc01",
                env_override: "IMAGEFLOW_ABI_BASELINE_V2_2_0",
                expected_abi_major: 3,
                expected_abi_minor: 1,
                url: "https://github.com/imazen/imageflow/releases/download/v2.2.0-rc01/imageflow-v2.2.0-rc01-1432f4c3-linux-x64.tar.gz",
                archive_sha256: "2e9bfdd6dd76118511ff72b1a67b6910abc58b72b9037fbe4f0575a58ed411ac",
                lib_sha256: Some("2ebb7ee2396b804261a934036de5f82c4afd3422dae2a38f8629d0a2d0d66651"),
                rid: "linux-x64",
                lib_filename: "libimageflow.so",
            })
        }
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        {
            None
        }
    }

    fn sha256_file_hex(path: &Path) -> Result<String, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let digest = Sha256::digest(&bytes);
        Ok(hex::encode(digest))
    }

    fn baseline_cache_dir() -> PathBuf {
        if let Some(dir) = std::env::var_os("IMAGEFLOW_ABI_BASELINE_DIR") {
            return PathBuf::from(dir);
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join("tmp").join("imageflow-abi-baselines");
        }
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("target").join("abi-baselines")
    }

    fn find_file_recursive(dir: &Path, filename: &str) -> Option<PathBuf> {
        let entries = std::fs::read_dir(dir).ok()?;
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if let Some(found) = find_file_recursive(&p, filename) {
                    return Some(found);
                }
            } else if p.file_name().and_then(|n| n.to_str()) == Some(filename) {
                return Some(p);
            }
        }
        None
    }

    pub fn resolve_pinned_release(spec: &PinnedRelease) -> Result<PathBuf, String> {
        // 1. Explicit env override
        if let Some(override_path) = std::env::var_os(spec.env_override) {
            let p = PathBuf::from(override_path);
            if p.exists() {
                return Ok(p);
            }
            return Err(format!("{} points to missing path {}", spec.env_override, p.display()));
        }

        // 2. Local NuGet package cache (~/.nuget/packages/imageflow.nativeruntime.<rid>/<ver>/...)
        if let Some(home) = std::env::var_os("HOME") {
            let nuget_path = PathBuf::from(home)
                .join(".nuget/packages")
                .join(format!("imageflow.nativeruntime.{}", spec.rid))
                .join(spec.nuget_ver)
                .join("runtimes")
                .join(spec.rid)
                .join("native")
                .join(spec.lib_filename);
            if nuget_path.exists() {
                if let Some(expected) = spec.lib_sha256 {
                    let actual = sha256_file_hex(&nuget_path)?;
                    if actual == expected {
                        return Ok(nuget_path);
                    }
                    eprintln!(
                        "Warning: NuGet cached {} sha256 mismatch ({actual} != {expected}); falling back to GH release",
                        nuget_path.display()
                    );
                } else {
                    return Ok(nuget_path);
                }
            }
        }

        // 3. Persistent baseline cache dir (never /tmp)
        let cache_dir = baseline_cache_dir().join(format!("{}-{}", spec.tag, spec.rid));
        let cached_lib = cache_dir.join(spec.lib_filename);
        if cached_lib.exists() {
            if let Some(expected) = spec.lib_sha256 {
                let actual = sha256_file_hex(&cached_lib)?;
                if actual == expected {
                    return Ok(cached_lib);
                }
            } else {
                return Ok(cached_lib);
            }
        }

        // 4. Download pinned GH release tarball, verify archive SHA-256, extract atomically
        std::fs::create_dir_all(&cache_dir)
            .map_err(|e| format!("create_dir_all {}: {e}", cache_dir.display()))?;
        let pid = std::process::id();
        let archive_part = cache_dir.join(format!("release.tar.gz.part.{pid}"));
        let archive_path = cache_dir.join("release.tar.gz");
        let extract_dir = cache_dir.join(format!("extract.{pid}"));

        let status = Command::new("curl")
            .args(["-fSL", "--retry", "3", "--retry-delay", "2", "-o"])
            .arg(&archive_part)
            .arg(spec.url)
            .status()
            .map_err(|e| format!("failed to run curl for {}: {e}", spec.url))?;
        if !status.success() {
            let _ = std::fs::remove_file(&archive_part);
            return Err(format!("curl failed ({status}) downloading {}", spec.url));
        }

        let got_sha = sha256_file_hex(&archive_part)?;
        if got_sha != spec.archive_sha256 {
            let _ = std::fs::remove_file(&archive_part);
            return Err(format!(
                "SHA-256 mismatch for {}: got {got_sha}, expected {}",
                spec.url, spec.archive_sha256
            ));
        }
        let _ = std::fs::rename(&archive_part, &archive_path);

        std::fs::create_dir_all(&extract_dir)
            .map_err(|e| format!("create_dir_all {}: {e}", extract_dir.display()))?;
        let tar_status = Command::new("tar")
            .args(["-xzf"])
            .arg(&archive_path)
            .arg("-C")
            .arg(&extract_dir)
            .status()
            .map_err(|e| format!("failed to run tar: {e}"))?;
        if !tar_status.success() {
            let _ = std::fs::remove_dir_all(&extract_dir);
            return Err(format!(
                "tar extraction failed ({tar_status}) for {}",
                archive_path.display()
            ));
        }

        let extracted_lib =
            find_file_recursive(&extract_dir, spec.lib_filename).ok_or_else(|| {
                format!("{} not found inside {}", spec.lib_filename, archive_path.display())
            })?;
        if let Some(expected_lib) = spec.lib_sha256 {
            let actual_lib = sha256_file_hex(&extracted_lib)?;
            if actual_lib != expected_lib {
                let _ = std::fs::remove_dir_all(&extract_dir);
                return Err(format!(
                    "Extracted {} SHA-256 mismatch: got {actual_lib}, expected {expected_lib}",
                    spec.lib_filename
                ));
            }
        }

        let lib_part = cache_dir.join(format!("{}.part.{pid}", spec.lib_filename));
        std::fs::copy(&extracted_lib, &lib_part).map_err(|e| format!("copy extracted lib: {e}"))?;
        std::fs::rename(&lib_part, &cached_lib).map_err(|e| format!("rename cached lib: {e}"))?;
        let _ = std::fs::remove_dir_all(&extract_dir);
        let _ = std::fs::remove_file(&archive_path);
        Ok(cached_lib)
    }

    /// Locate current `HEAD` cdylib (`target/{debug,release}/libimageflow.{so,dylib}`).
    pub fn locate_current_head_cdylib() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os("IMAGEFLOW_ABI_CURRENT_LIB") {
            let path = PathBuf::from(p);
            if path.exists() {
                return Some(path);
            }
        }
        let lib_name =
            if cfg!(target_os = "macos") { "libimageflow.dylib" } else { "libimageflow.so" };
        if let Ok(exe) = std::env::current_exe() {
            // Walk up ancestors of the test binary (handles both target/<profile>/deps/
            // and Cargo build-dir target/<profile>/build/<pkg>/<hash>/out/ layouts).
            for anc in exe.ancestors().skip(1).take(6) {
                let candidate = anc.join(lib_name);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }
        let target_root = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("target"));
        for profile in ["debug", "release"] {
            let candidate = target_root.join(profile).join(lib_name);
            if candidate.exists() {
                return Some(candidate);
            }
        }
        None
    }

    // ========================================================================
    // Side-by-side comparison harness & structured summary report
    // ========================================================================

    #[allow(dead_code)]
    pub struct CaseComparison {
        pub name: String,
        pub category: CaseCategory,
        pub worst_diff: Option<FrameDiff>,
    }

    pub struct ParityPolicy {
        /// Require 0-LSB exact match on every case.
        pub strict_zero_lsb: bool,
        /// Cases where the pinned prior release is known to fail with HTTP 500 while HEAD succeeds
        /// (documented prior-release bugs fixed in HEAD).
        pub expected_baseline_failures: &'static [&'static str],
        /// Cases with documented prior-release pixel bugs fixed in HEAD (or GIF transparency loss
        /// in legacy gif crate, or legacy RGB-PNG-as-Bgra32 decode vs ZenPngDecoder Bgr32).
        pub expected_prior_release_pixel_diffs: &'static [&'static str],
        /// Maximum allowed visually-weighted pixel delta (`max_vis_delta`) on non-allowlisted
        /// resampling/compositing cases (`ExactPixels` always requires 0-LSB!).
        pub max_allowed_vis_delta: u8,
    }

    pub fn compare_side_by_side(
        baseline: &DynImageflow,
        baseline_label: &str,
        cases: &[GraphCase],
        policy: &ParityPolicy,
    ) -> Vec<CaseComparison> {
        let mut results = Vec::with_capacity(cases.len());
        let mut exact_0 = 0usize;
        let mut vis_le_1 = 0usize;
        let mut vis_2_3 = 0usize;
        let mut vis_gt_3 = 0usize;
        let mut err_match = 0usize;
        let mut baseline_known_bug_fixes = 0usize;
        let mut hard_mismatches: Vec<String> = Vec::new();
        let mut worst_list: Vec<(u8, u8, f64, String)> = Vec::new();

        for case in cases {
            let head_res = run_case_via_head_core(case);
            let base_res = baseline.execute_case(case);

            match (base_res, head_res) {
                (Err((b_code, _)), Err((h_code, _))) => {
                    if case.category != CaseCategory::ExpectedError {
                        hard_mismatches.push(format!(
                            "{}: BOTH failed unexpectedly ({baseline_label}=HTTP {b_code}, HEAD=HTTP {h_code})",
                            case.name
                        ));
                    } else {
                        err_match += 1;
                    }
                    results.push(CaseComparison {
                        name: case.name.clone(),
                        category: case.category,
                        worst_diff: None,
                    });
                }
                (Ok(_), Err((h_code, h_msg))) => {
                    hard_mismatches.push(format!(
                        "{}: {baseline_label} succeeded, HEAD failed (HTTP {h_code}): {h_msg}",
                        case.name
                    ));
                    results.push(CaseComparison {
                        name: case.name.clone(),
                        category: case.category,
                        worst_diff: None,
                    });
                }
                (Err((b_code, b_msg)), Ok(_)) => {
                    if policy.expected_baseline_failures.contains(&case.name.as_str()) {
                        baseline_known_bug_fixes += 1;
                    } else {
                        hard_mismatches.push(format!(
                            "{}: HEAD succeeded, {baseline_label} failed (HTTP {b_code}): {b_msg}",
                            case.name
                        ));
                    }
                    results.push(CaseComparison {
                        name: case.name.clone(),
                        category: case.category,
                        worst_diff: None,
                    });
                }
                (Ok(base_outs), Ok(head_outs)) => {
                    if case.category == CaseCategory::ExpectedError {
                        hard_mismatches
                            .push(format!("{}: expected error, both returned HTTP 200", case.name));
                        continue;
                    }
                    assert_eq!(base_outs.len(), head_outs.len());
                    let mut case_worst: Option<FrameDiff> = None;

                    for ((b_id, b_bytes), (h_id, h_bytes)) in base_outs.iter().zip(head_outs.iter())
                    {
                        assert_eq!(b_id, h_id);
                        let b_frames = decode_any_frames(b_bytes).unwrap_or_else(|e| {
                            panic!("{}: decode {baseline_label} out {b_id}: {e}", case.name)
                        });
                        let h_frames = decode_any_frames(h_bytes).unwrap_or_else(|e| {
                            panic!("{}: decode HEAD out {h_id}: {e}", case.name)
                        });
                        if b_frames.len() != h_frames.len() {
                            hard_mismatches.push(format!(
                                "{}: frame count mismatch on out {b_id}: {baseline_label}={}, HEAD={}",
                                case.name,
                                b_frames.len(),
                                h_frames.len()
                            ));
                            continue;
                        }
                        for (fi, (bf, hf)) in b_frames.iter().zip(h_frames.iter()).enumerate() {
                            let diff = compare_frames(bf, hf);
                            if !diff.dims_match {
                                hard_mismatches.push(format!(
                                    "{}#{}@f{}: dims mismatch: {baseline_label}={}x{}, HEAD={}x{}",
                                    case.name, b_id, fi, bf.w, bf.h, hf.w, hf.h
                                ));
                            } else if diff.max_vis_delta > 3
                                && std::env::var_os("ABI_PARITY_VERBOSE").is_some()
                            {
                                let mut samples = Vec::new();
                                for y in 0..bf.h {
                                    for x in 0..bf.w {
                                        let i = ((y * bf.w + x) * 4) as usize;
                                        let bp = &bf.rgba[i..i + 4];
                                        let hp = &hf.rgba[i..i + 4];
                                        if bp[3] == 0 && hp[3] == 0 {
                                            continue;
                                        }
                                        let md = (0..4)
                                            .map(|c| bp[c].abs_diff(hp[c]))
                                            .max()
                                            .unwrap_or(0);
                                        if md > 3 {
                                            samples
                                                .push(format!("({x},{y}):base={bp:?} head={hp:?}"));
                                            if samples.len() >= 3 {
                                                break;
                                            }
                                        }
                                    }
                                    if samples.len() >= 3 {
                                        break;
                                    }
                                }
                                let json_str =
                                    serde_json::to_string(&case.framewise).unwrap_or_default();
                                eprintln!(
                                    "  [VERBOSE] {}#{}@f{} ({}x{}) vis={} max_ch={:?} diff_px={}/{} zensim={:.2}\n    samples: {}\n    graph: {}",
                                    case.name,
                                    b_id,
                                    fi,
                                    bf.w,
                                    bf.h,
                                    diff.max_vis_delta,
                                    diff.max_ch_delta,
                                    diff.differing_pixels,
                                    diff.total_pixels,
                                    diff.zensim_score,
                                    samples.join(" | "),
                                    json_str,
                                );
                            }
                            let is_worse = match case_worst {
                                None => true,
                                Some(prev) => {
                                    !diff.dims_match
                                        || diff.max_vis_delta > prev.max_vis_delta
                                        || (diff.max_vis_delta == prev.max_vis_delta
                                            && diff.max_delta > prev.max_delta)
                                }
                            };
                            if is_worse {
                                case_worst = Some(diff);
                            }
                        }
                    }

                    if let Some(d) = case_worst {
                        match d.max_vis_delta {
                            0 if d.max_delta == 0 => exact_0 += 1,
                            0..=1 => vis_le_1 += 1,
                            2..=3 => vis_2_3 += 1,
                            _ => vis_gt_3 += 1,
                        }
                        if d.max_vis_delta > 0 || d.max_delta > 0 {
                            let allowlisted = policy
                                .expected_prior_release_pixel_diffs
                                .contains(&case.name.as_str());
                            let tag = if allowlisted { " [known-prior-diff]" } else { "" };
                            worst_list.push((
                                d.max_vis_delta,
                                d.max_delta,
                                d.zensim_score,
                                format!(
                                    "{} ({:?}){tag}: vis={} max_ch={:?} diff_px={}/{} zensim={:.2}",
                                    case.name,
                                    case.category,
                                    d.max_vis_delta,
                                    d.max_ch_delta,
                                    d.differing_pixels,
                                    d.total_pixels,
                                    d.zensim_score
                                ),
                            ));
                        }
                        let allowlisted =
                            policy.expected_prior_release_pixel_diffs.contains(&case.name.as_str());
                        if policy.strict_zero_lsb && (d.max_delta > 0 || !d.dims_match) {
                            hard_mismatches.push(format!(
                                "{}: expected 0-LSB exact match vs {baseline_label}, got {:?}",
                                case.name, d
                            ));
                        } else if !allowlisted {
                            if case.category == CaseCategory::ExactPixels && d.max_delta > 0 {
                                hard_mismatches.push(format!(
                                    "{}: ExactPixels case diverged vs {baseline_label}: max_ch={:?} diff_px={}/{}",
                                    case.name, d.max_ch_delta, d.differing_pixels, d.total_pixels
                                ));
                            } else if d.max_vis_delta > policy.max_allowed_vis_delta {
                                hard_mismatches.push(format!(
                                    "{}: vis_delta {} > {} vs {baseline_label} (max_ch={:?}, diff_px={}/{}, zensim={:.2})",
                                    case.name,
                                    d.max_vis_delta,
                                    policy.max_allowed_vis_delta,
                                    d.max_ch_delta,
                                    d.differing_pixels,
                                    d.total_pixels,
                                    d.zensim_score
                                ));
                            }
                        }
                    }

                    results.push(CaseComparison {
                        name: case.name.clone(),
                        category: case.category,
                        worst_diff: case_worst,
                    });
                }
            }
        }

        worst_list.sort_by(|a, b| {
            b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.total_cmp(&b.2))
        });

        eprintln!(
            "\n=== Side-by-side ABI parity: HEAD vs {baseline_label} (ABI {}.{}) ===",
            baseline.abi_major, baseline.abi_minor
        );
        eprintln!(
            "Total={} | exact_0LSB={} | vis<=1LSB={} | vis2-3LSB={} | vis>3LSB={} | err_match={} | known_prior_fixes={} | hard_mismatches={}",
            cases.len(),
            exact_0,
            vis_le_1,
            vis_2_3,
            vis_gt_3,
            err_match,
            baseline_known_bug_fixes,
            hard_mismatches.len()
        );
        if !worst_list.is_empty() {
            eprintln!("Top visually-weighted divergences (up to 25):");
            for (_, _, _, line) in worst_list.iter().take(25) {
                eprintln!("  {line}");
            }
        }
        if !hard_mismatches.is_empty() {
            eprintln!("Hard mismatches ({}):", hard_mismatches.len());
            for m in hard_mismatches.iter().take(30) {
                eprintln!("  ! {m}");
            }
        }

        assert!(
            hard_mismatches.is_empty(),
            "Hard ABI parity mismatches vs {baseline_label} ({}):\n{}",
            hard_mismatches.len(),
            hard_mismatches.into_iter().take(30).collect::<Vec<_>>().join("\n")
        );

        results
    }
}

#[cfg(all(unix, not(target_env = "musl")))]
#[test]
fn test_abi_head_cdylib_matches_core_bit_identical() {
    let Some(cdylib_path) = dyn_abi::locate_current_head_cdylib() else {
        if std::env::var_os("IMAGEFLOW_ABI_REQUIRE_CDYLIB").is_some() {
            panic!(
                "Current HEAD libimageflow cdylib not found next to test binary; run `cargo build -p imageflow_abi` first (or set IMAGEFLOW_ABI_CURRENT_LIB)"
            );
        }
        eprintln!(
            "Skipping HEAD cdylib dlopen check: libimageflow cdylib not built yet (run `cargo build -p imageflow_abi` or set IMAGEFLOW_ABI_REQUIRE_CDYLIB=1 to require)"
        );
        return;
    };
    let head_abi = dyn_abi::DynImageflow::load(&cdylib_path, "HEAD-cdylib")
        .expect("dlopen current HEAD cdylib");
    assert_eq!(head_abi.abi_major, 3, "expected HEAD ABI major 3");
    assert!(
        head_abi.abi_minor >= 3,
        "expected HEAD ABI minor >= 3, got {}.{}",
        head_abi.abi_major,
        head_abi.abi_minor
    );

    let cases = build_all_cases();
    let policy = dyn_abi::ParityPolicy {
        strict_zero_lsb: true,
        expected_baseline_failures: &[],
        expected_prior_release_pixel_diffs: &[],
        max_allowed_vis_delta: 0,
    };
    dyn_abi::compare_side_by_side(&head_abi, "HEAD-cdylib", &cases, &policy);
}

#[cfg(all(unix, not(target_env = "musl")))]
#[test]
fn test_abi_side_by_side_vs_v2_3_1_rc01() {
    let Some(spec) = dyn_abi::pinned_v2_3_1_rc01() else {
        eprintln!("Skipping v2.3.1-rc01 side-by-side test: no pinned binary for this host target");
        return;
    };
    let lib_path = dyn_abi::resolve_pinned_release(&spec).expect("resolve pinned v2.3.1-rc01");
    let baseline =
        dyn_abi::DynImageflow::load(&lib_path, spec.tag).expect("dlopen pinned v2.3.1-rc01");
    assert_eq!(
        (baseline.abi_major, baseline.abi_minor),
        (spec.expected_abi_major, spec.expected_abi_minor),
        "loaded library ABI version does not match pinned {}",
        spec.tag
    );

    let cases = build_all_cases();
    // Documented v2.3.1-rc01 behaviors intentionally improved in HEAD:
    // - `l2_cmd_animated_gif_with_watermark`: v2.3.1-rc01 crashes with HTTP 500
    //   (`LibPNG decoder disposed before call to read_frame` on frame 2); HEAD succeeds.
    // - Animated GIFs (`l2_cmd_animated_gif_resize_rotate_pad`, `l3_dag_animated_gif_graph_resample`):
    //   v2.3.1-rc01 legacy GIF encoder drops transparency (turns transparent bg opaque black);
    //   HEAD (zengif) preserves transparent pixels.
    // - Opaque RGB PNG decoded as `Bgr32` in ZenPngDecoder vs `Bgra32` in legacy libpng_decoder
    //   (and `drain_resize_u8` normalizing unused Bgr32 alpha to 255 vs stale 0 in v2.3.1-rc01):
    //   `l4_rand_dag_081`, `082`, `025`, `033`, `171`, `l4_rand_cmd_136`.
    // - `alpha_u8 == 0` RGB zeroing on `Bgr32` Overwrite:
    //   `l1_draw_canvas_transparent_bgr32_overwrite_{full,subrect}_alpha_in`.
    // - Ginseng negative-lobe alpha clamping at sharp transparent/edge transitions over
    //   `BlendWithSelf` (v2.3.1-rc01 let negative ringing bleed into composite; HEAD clamps cleanly):
    //   `l2_cmd_watermark_stacked_image_and_canvas_on_pad`,
    //   `l2_cmd_watermark_canvas_pct_distort_and_min_skip`,
    //   `l4_rand_dag_003`, `l4_rand_dag_083`, `l4_rand_dag_161`.
    let policy = dyn_abi::ParityPolicy {
        strict_zero_lsb: false,
        expected_baseline_failures: &["l2_cmd_animated_gif_with_watermark"],
        expected_prior_release_pixel_diffs: &[
            "l2_cmd_animated_gif_resize_rotate_pad",
            "l3_dag_animated_gif_graph_resample",
            "l1_draw_canvas_transparent_bgr32_overwrite_full_alpha_in",
            "l1_draw_canvas_transparent_bgr32_overwrite_subrect_alpha_in",
            "l2_cmd_watermark_stacked_image_and_canvas_on_pad",
            "l2_cmd_watermark_canvas_pct_distort_and_min_skip",
            "l4_rand_dag_003",
            "l4_rand_dag_025",
            "l4_rand_dag_033",
            "l4_rand_dag_081",
            "l4_rand_dag_082",
            "l4_rand_dag_083",
            "l4_rand_dag_161",
            "l4_rand_dag_171",
            "l4_rand_cmd_136",
        ],
        max_allowed_vis_delta: 20,
    };
    let _ = dyn_abi::compare_side_by_side(&baseline, spec.tag, &cases, &policy);
}

#[cfg(all(unix, not(target_env = "musl")))]
#[test]
fn test_abi_side_by_side_vs_v2_2_0_rc01() {
    let Some(spec) = dyn_abi::pinned_v2_2_0_rc01() else {
        eprintln!("Skipping v2.2.0-rc01 side-by-side test: no pinned binary for this host target");
        return;
    };
    let lib_path = dyn_abi::resolve_pinned_release(&spec).expect("resolve pinned v2.2.0-rc01");
    let baseline =
        dyn_abi::DynImageflow::load(&lib_path, spec.tag).expect("dlopen pinned v2.2.0-rc01");
    assert_eq!(
        (baseline.abi_major, baseline.abi_minor),
        (spec.expected_abi_major, spec.expected_abi_minor),
        "loaded library ABI version does not match pinned {}",
        spec.tag
    );

    let cases = build_all_cases();
    // v2.2.0-rc01 predates BOTH the v2.3.1-rc01 `copy_rect` Bgra32->Bgr32 promotion fix
    // (8 random DAG HTTP 500s) and the v2.3.1-rc01 `blend_matte` fix (alpha==0 + double demultiply),
    // as well as all HEAD improvements listed in `test_abi_side_by_side_vs_v2_3_1_rc01`.
    // Here we strictly verify zero unexpected crashes/dimension mismatches and ExactPixels 0-LSB!
    let policy = dyn_abi::ParityPolicy {
        strict_zero_lsb: false,
        expected_baseline_failures: &[
            "l2_cmd_animated_gif_with_watermark",
            "l4_rand_dag_006",
            "l4_rand_dag_027",
            "l4_rand_dag_083",
            "l4_rand_dag_086",
            "l4_rand_dag_090",
            "l4_rand_dag_125",
            "l4_rand_dag_137",
            "l4_rand_dag_186",
        ],
        expected_prior_release_pixel_diffs: &[],
        // v2.2.0-rc01 had the unfixed `blend_matte` bug on transparent pixels, so allow
        // resampling/matte pixel deltas up to 255 while still enforcing ExactPixels 0-LSB,
        // exact dimensions, frame counts, and error parity across all 354 cases.
        max_allowed_vis_delta: 255,
    };
    let _ = dyn_abi::compare_side_by_side(&baseline, spec.tag, &cases, &policy);
}
