use crate::codecs::lcms_transform::LcmsTransformCache;
#[cfg(feature = "moxcms")]
use crate::codecs::moxcms_transform::MoxcmsTransformCache;
use crate::codecs::source_profile::SourceProfile;
#[cfg(feature = "moxcms")]
use crate::errors::ErrorKind;
use crate::graphics::bitmaps::BitmapWindowMut;
use crate::Result;

/// Selects which Pure safe-Rust CMS backend to use for color profile transforms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CmsBackend {
    /// Pure safe-Rust Little CMS 2.20 port (`lcms`). Default.
    /// Supports ICC (RGB/Gray/CMYK), CICP, and gAMA+cHRM.
    #[default]
    Lcms,
    /// Pure safe-Rust `moxcms` backend (requires the `moxcms` feature).
    /// Supports ICC (RGB/Gray/CMYK), CICP, and gAMA+cHRM.
    Moxcms,
    /// Run both `Lcms` and `Moxcms` (when the `moxcms` feature is enabled),
    /// compare outputs, and warn on divergence exceeding threshold.
    /// Uses `Lcms` as the canonical output.
    Both,
}

/// Process-wide CMS backend override. Stored as u8 matching CmsBackend discriminants.
/// 0 = no override (use default), 1 = Lcms, 2 = Moxcms, 3 = Both.
static CMS_BACKEND_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// When true, CMS diagnostic messages (Both-mode divergence, warnings) print to stderr.
/// Off by default. Enable via `CmsBackend::enable_stderr_diagnostics()`.
static CMS_STDERR_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn cms_eprintln(args: std::fmt::Arguments<'_>) {
    if CMS_STDERR_ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
        eprintln!("{args}");
    }
}

impl CmsBackend {
    /// Enable CMS diagnostic messages to stderr (Both-mode divergence, warnings).
    pub fn enable_stderr_diagnostics() {
        CMS_STDERR_ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Set the process-wide CMS backend. All subsequently created Contexts will use this.
    pub fn set_process_default(backend: CmsBackend) {
        let val = match backend {
            CmsBackend::Lcms => 1,
            CmsBackend::Moxcms => 2,
            CmsBackend::Both => 3,
        };
        CMS_BACKEND_OVERRIDE.store(val, std::sync::atomic::Ordering::Relaxed);
    }

    /// Returns the process-wide CMS backend override, or the default (`CmsBackend::Lcms`).
    pub fn process_default() -> CmsBackend {
        match CMS_BACKEND_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
            1 => CmsBackend::Lcms,
            2 => CmsBackend::Moxcms,
            3 => CmsBackend::Both,
            _ => Default::default(),
        }
    }

    /// Returns the CMS backend for new Context instances.
    pub(crate) fn default_for_context() -> CmsBackend {
        Self::process_default()
    }
}

/// Dispatch a source profile → sRGB transform to the selected native Rust backend.
///
/// If the profile is sRGB, this is a no-op regardless of backend.
/// So is a CMYK ICC profile on non-CMYK data: the profile is ignored, and the image decodes
/// as it does without one.
pub fn transform_to_srgb(frame: &mut BitmapWindowMut<u8>, profile: &SourceProfile) -> Result<()> {
    if profile.is_srgb() || profile.is_cmyk_icc_on_non_cmyk_data() {
        return Ok(());
    }

    match CmsBackend::default_for_context() {
        CmsBackend::Lcms => LcmsTransformCache::transform_to_srgb(frame, profile),
        #[cfg(feature = "moxcms")]
        CmsBackend::Moxcms => MoxcmsTransformCache::transform_to_srgb(frame, profile),
        #[cfg(not(feature = "moxcms"))]
        CmsBackend::Moxcms => Err(nerror!(
            crate::errors::ErrorKind::CodecDisabledError,
            "CmsBackend::Moxcms requires enabling the `moxcms` feature"
        )),
        #[cfg(feature = "moxcms")]
        CmsBackend::Both => transform_both(frame, profile),
        #[cfg(not(feature = "moxcms"))]
        CmsBackend::Both => LcmsTransformCache::transform_to_srgb(frame, profile),
    }
}

#[cfg(feature = "moxcms")]
fn transform_both(frame: &mut BitmapWindowMut<u8>, profile: &SourceProfile) -> Result<()> {
    let w = frame.w() as usize;
    let h = frame.h() as usize;
    let row_bytes = w * 4;
    let total_bytes = row_bytes * h;

    // Save input pixels before transforming in-place.
    let mut input_copy = Vec::with_capacity(total_bytes);
    for line in frame.scanlines() {
        input_copy.extend_from_slice(&line.row()[..row_bytes]);
    }

    // Run canonical Pure safe-Rust `lcms` in-place on frame.
    LcmsTransformCache::transform_to_srgb(frame, profile)?;

    let mut lcms_out = Vec::with_capacity(total_bytes);
    for line in frame.scanlines() {
        lcms_out.extend_from_slice(&line.row()[..row_bytes]);
    }

    // Restore original input and run `moxcms` for comparison.
    for (y, mut line) in frame.scanlines().enumerate() {
        let start = y * row_bytes;
        line.row_mut()[..row_bytes].copy_from_slice(&input_copy[start..start + row_bytes]);
    }

    let moxcms_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        MoxcmsTransformCache::transform_to_srgb(frame, profile)
    }));

    match moxcms_result {
        Ok(Ok(())) => {
            let mut max_delta: u8 = 0;
            let mut diff_pixels: usize = 0;
            let mut max_delta_alpha: u8 = 0;
            for (y, line) in frame.scanlines().enumerate() {
                let l_row = &lcms_out[y * row_bytes..(y + 1) * row_bytes];
                let m_row = &line.row()[..row_bytes];
                for (l_px, m_px) in l_row.as_chunks::<4>().0.iter().zip(m_row.as_chunks::<4>().0) {
                    let db = l_px[0].abs_diff(m_px[0]);
                    let dg = l_px[1].abs_diff(m_px[1]);
                    let dr = l_px[2].abs_diff(m_px[2]);
                    let da = l_px[3].abs_diff(m_px[3]);
                    let rgb_max = db.max(dg).max(dr);
                    if rgb_max > 0 {
                        diff_pixels += 1;
                    }
                    max_delta = max_delta.max(rgb_max);
                    max_delta_alpha = max_delta_alpha.max(da);
                }
            }
            let threshold: u8 = if matches!(profile, SourceProfile::CmykIcc(_)) { 5 } else { 2 };
            if max_delta > threshold || max_delta_alpha > 0 {
                let pct = (diff_pixels as f64 / (w * h).max(1) as f64) * 100.0;
                cms_eprintln(format_args!(
                    "[CMS Both] lcms vs moxcms divergence ({w}x{h}): max_rgb_delta={max_delta}, \
                     max_alpha_delta={max_delta_alpha}, diff_pixels={diff_pixels} ({pct:.1}%)"
                ));
            }
        }
        Ok(Err(e)) => {
            cms_eprintln(format_args!("[CMS Both] moxcms returned error (lcms succeeded): {e}"));
        }
        Err(_) => {
            cms_eprintln(format_args!("[CMS Both] moxcms panicked (lcms succeeded)"));
        }
    }

    // Restore canonical `lcms` output onto frame.
    for (y, mut line) in frame.scanlines().enumerate() {
        let start = y * row_bytes;
        line.row_mut()[..row_bytes].copy_from_slice(&lcms_out[start..start + row_bytes]);
    }
    let _ = ErrorKind::ColorProfileError;
    Ok(())
}
