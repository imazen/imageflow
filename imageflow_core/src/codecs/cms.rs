use crate::codecs::source_profile::SourceProfile;
use crate::errors::{ErrorCategory, ErrorKind};
use crate::graphics::bitmaps::{Bitmap, PixelLayout};
use crate::{FlowError, Result};
use std::sync::{Arc, Mutex, PoisonError};
use zenhash::Xxh3;
use zenpixels::{
    AlphaMode, ChannelOrder, ColorSpace, CustomPrimaries, Gamma, PeakSource, PixelBuf, PixelFormat,
    Primaries, RenderingIntent, SampleLayout, SampleType, SignalRange, Transfer,
};
#[cfg(feature = "moxcms")]
use zenpixels_convert::MoxCms;
use zenpixels_convert::{
    AlphaPolicy, ColorServices, ConvertPolicy, GamutPolicy, Lcms, PixelPlan, RowPlan,
};

/// Selects which Pure safe-Rust CMS backend to use for color profile transforms.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CmsBackend {
    /// Pure safe-Rust Little CMS 2.20 port (`lcms` via `zenpixels-convert`). Default.
    /// Supports ICC (RGB/Gray/CMYK), CICP, and gAMA+cHRM.
    #[default]
    Lcms,
    /// Pure safe-Rust `moxcms` backend (via `zenpixels-convert`, requires `moxcms` feature).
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

#[cfg(feature = "moxcms")]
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

const PLAN_CACHE_CAPACITY: usize = 16;

/// Small LRU cache of compiled `RowPlan`s so server workloads reuse ICC/CMYK CLUTs.
static PLAN_CACHE: Mutex<Vec<(u64, Arc<RowPlan>)>> = Mutex::new(Vec::new());

fn cached_row_plan(key: u64, build: impl FnOnce() -> Result<RowPlan>) -> Result<Arc<RowPlan>> {
    {
        let mut cache = PLAN_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pos) = cache.iter().position(|(k, _)| *k == key) {
            let entry = cache.remove(pos);
            let plan = Arc::clone(&entry.1);
            cache.push(entry);
            return Ok(plan);
        }
    }
    let plan = Arc::new(build()?);
    let mut cache = PLAN_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(pos) = cache.iter().position(|(k, _)| *k == key) {
        let entry = cache.remove(pos);
        let existing = Arc::clone(&entry.1);
        cache.push(entry);
        return Ok(existing);
    }
    if cache.len() >= PLAN_CACHE_CAPACITY {
        cache.remove(0);
    }
    cache.push((key, Arc::clone(&plan)));
    Ok(plan)
}

#[derive(Clone, Copy)]
enum SingleBackend {
    Lcms,
    #[cfg(feature = "moxcms")]
    Moxcms,
}

impl SingleBackend {
    fn tag(self) -> u8 {
        match self {
            SingleBackend::Lcms => 1,
            #[cfg(feature = "moxcms")]
            SingleBackend::Moxcms => 2,
        }
    }

    fn color_services(self) -> ColorServices {
        match self {
            SingleBackend::Lcms => ColorServices::with_cms_binding(Lcms::binding()),
            #[cfg(feature = "moxcms")]
            SingleBackend::Moxcms => ColorServices::with_cms_binding(MoxCms::binding()),
        }
    }

    /// Rendering intent used for ICC profiles.
    ///
    /// Note (`#804`): `Lcms` uses `Perceptual` to preserve existing Imageflow
    /// ICC visual baselines, while optional `Moxcms` uses `RelativeColorimetric`
    /// (matching browsers/Skia for RGB profiles). Both backends share identical
    /// CICP/BT.2446A HDR tone mapping.
    fn intent_for_icc(self) -> RenderingIntent {
        match self {
            SingleBackend::Lcms => RenderingIntent::Perceptual,
            #[cfg(feature = "moxcms")]
            SingleBackend::Moxcms => RenderingIntent::RelativeColorimetric,
        }
    }
}

fn cache_key(backend: SingleBackend, profile: &SourceProfile) -> u64 {
    let mut h = Xxh3::new();
    h.update(&[backend.tag()]);
    match profile {
        SourceProfile::Srgb => h.update(&[0]),
        SourceProfile::IccProfile(bytes) => {
            h.update(&[1]);
            h.update(bytes);
        }
        SourceProfile::IccProfileGray(bytes) => {
            h.update(&[2]);
            h.update(bytes);
        }
        SourceProfile::CmykIcc(bytes) => {
            h.update(&[3]);
            h.update(bytes);
        }
        SourceProfile::Cicp {
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range,
        } => {
            h.update(&[
                4,
                *color_primaries,
                *transfer_characteristics,
                *matrix_coefficients,
                u8::from(*full_range),
            ]);
        }
        SourceProfile::GammaPrimaries {
            gamma,
            white_x,
            white_y,
            red_x,
            red_y,
            green_x,
            green_y,
            blue_x,
            blue_y,
        } => {
            h.update(&[5]);
            for v in [gamma, white_x, white_y, red_x, red_y, green_x, green_y, blue_x, blue_y] {
                h.update(&v.to_ne_bytes());
            }
        }
    }
    h.digest()
}

fn cicp_color_space(
    color_primaries: u8,
    transfer_characteristics: u8,
    full_range: bool,
    alpha: AlphaMode,
) -> Result<ColorSpace> {
    let primaries = if color_primaries == 2 {
        Primaries::Bt709
    } else {
        Primaries::from_cicp(color_primaries).ok_or_else(|| {
            nerror!(
                ErrorKind::ColorProfileError,
                "Unsupported CICP color primaries code: {}",
                color_primaries
            )
        })?
    };
    let transfer = if transfer_characteristics == 2 {
        Transfer::Srgb
    } else {
        Transfer::from_cicp(transfer_characteristics).ok_or_else(|| {
            nerror!(
                ErrorKind::ColorProfileError,
                "Unsupported CICP transfer characteristics code: {}",
                transfer_characteristics
            )
        })?
    };
    let range = if full_range { SignalRange::Full } else { SignalRange::Narrow };
    Ok(ColorSpace::rgb(primaries, transfer, range, alpha, None))
}

fn hdr_display_policy(services: &ColorServices) -> ConvertPolicy {
    ConvertPolicy::display_sdr_bt2408()
        .with_gamut(GamutPolicy::SoftCompress)
        .with_alpha(AlphaPolicy::DiscardUnchecked)
        .with_icc_substitution(false)
        .with_color_services(services)
}

fn build_plan(backend: SingleBackend, profile: &SourceProfile) -> Result<RowPlan> {
    let services = backend.color_services();
    let policy = if profile.is_hdr() {
        hdr_display_policy(&services)
    } else {
        ConvertPolicy::permissive()
            .with_icc_substitution(false)
            .with_tone_mapping(false)
            .with_color_services(&services)
    };

    let (src_fmt, dst_fmt) = match profile {
        SourceProfile::Srgb => (PixelFormat::RGBA8_SRGB, PixelFormat::RGBA8_SRGB),
        SourceProfile::IccProfile(bytes) => {
            let cs = ColorSpace::icc(
                Arc::from(bytes.as_slice()),
                3,
                AlphaMode::Straight,
                backend.intent_for_icc(),
            );
            let src = PixelFormat::new(SampleLayout::RGBA8, cs).map_err(|e| {
                FlowError::from_at_error(ErrorKind::ColorProfileError, "ICC RGB format", &e)
            })?;
            (src, PixelFormat::RGBA8_SRGB)
        }
        SourceProfile::IccProfileGray(bytes) => {
            let cs = ColorSpace::icc(
                Arc::from(bytes.as_slice()),
                1,
                AlphaMode::Straight,
                backend.intent_for_icc(),
            );
            let src = PixelFormat::new(SampleLayout::GRAYA8, cs).map_err(|e| {
                FlowError::from_at_error(ErrorKind::ColorProfileError, "ICC Gray format", &e)
            })?;
            (src, PixelFormat::RGBA8_SRGB)
        }
        SourceProfile::CmykIcc(bytes) => {
            let cs = ColorSpace::icc(
                Arc::from(bytes.as_slice()),
                4,
                AlphaMode::None,
                backend.intent_for_icc(),
            );
            let src =
                PixelFormat::new(SampleLayout::new(SampleType::U8, ChannelOrder::CmykInverted), cs)
                    .map_err(|e| {
                        FlowError::from_at_error(
                            ErrorKind::ColorProfileError,
                            "ICC CMYK format",
                            &e,
                        )
                    })?;
            let dst = PixelFormat::new(
                SampleLayout::RGBA8,
                ColorSpace::SRGB.with_alpha(AlphaMode::Opaque),
            )
            .map_err(|e| {
                FlowError::from_at_error(ErrorKind::ColorProfileError, "sRGB opaque dst", &e)
            })?;
            (src, dst)
        }
        SourceProfile::Cicp { color_primaries, transfer_characteristics, full_range, .. } => {
            let cs = cicp_color_space(
                *color_primaries,
                *transfer_characteristics,
                *full_range,
                AlphaMode::Straight,
            )?;
            let src = PixelFormat::new(SampleLayout::RGBA8, cs).map_err(|e| {
                FlowError::from_at_error(ErrorKind::ColorProfileError, "CICP format", &e)
            })?;
            (src, PixelFormat::RGBA8_SRGB)
        }
        SourceProfile::GammaPrimaries {
            gamma,
            white_x,
            white_y,
            red_x,
            red_y,
            green_x,
            green_y,
            blue_x,
            blue_y,
        } => {
            let primaries = CustomPrimaries::new(
                (*red_x as f32, *red_y as f32),
                (*green_x as f32, *green_y as f32),
                (*blue_x as f32, *blue_y as f32),
                (*white_x as f32, *white_y as f32),
            )
            .ok_or_else(|| {
                nerror!(ErrorKind::ColorProfileError, "Invalid PNG cHRM chromaticities")
            })?;
            let decoded_gamma = Gamma::from_encoding_gamma(*gamma as f32).ok_or_else(|| {
                nerror!(ErrorKind::ColorProfileError, "Invalid PNG gAMA value: {}", gamma)
            })?;
            let cs = ColorSpace::rgb_custom(
                primaries,
                Transfer::Gamma(decoded_gamma),
                SignalRange::Full,
                AlphaMode::Straight,
                None,
            );
            let src = PixelFormat::new(SampleLayout::RGBA8, cs).map_err(|e| {
                FlowError::from_at_error(ErrorKind::ColorProfileError, "gAMA+cHRM format", &e)
            })?;
            (src, PixelFormat::RGBA8_SRGB)
        }
    };

    RowPlan::build(src_fmt, dst_fmt, &policy, None).map_err(|e| {
        FlowError::from_at_error(ErrorKind::ColorProfileError, "CMS RowPlan build", &e)
    })
}

fn transform_with_backend(
    frame: &mut Bitmap,
    profile: &SourceProfile,
    backend: SingleBackend,
) -> Result<()> {
    if frame.pixel_layout() != PixelLayout::RGBA {
        return Err(nerror!(
            ErrorKind::Category(ErrorCategory::InternalError),
            "Color profile application is only supported for 4-channel RGBA canvases"
        ));
    }
    let w = frame.w();
    if w == 0 || frame.h() == 0 {
        return Ok(());
    }
    let plan = cached_row_plan(cache_key(backend, profile), || build_plan(backend, profile))?;
    if plan.is_identity() {
        return Ok(());
    }

    if matches!(profile, SourceProfile::IccProfileGray(_)) {
        let mut graya_row = vec![0u8; w as usize * 2];
        for row in frame.rows_mut() {
            for (px, ga) in row.as_chunks::<4>().0.iter().zip(graya_row.as_chunks_mut::<2>().0) {
                ga[0] = px[0];
                ga[1] = px[3];
            }
            plan.convert_row(&graya_row, row, w).map_err(|e| {
                FlowError::from_at_error(ErrorKind::ColorProfileError, "CMS gray row", &e)
            })?;
        }
    } else {
        let row_bytes = w as usize * 4;
        let mut row_scratch = vec![0u8; row_bytes];
        for row in frame.rows_mut() {
            row_scratch.copy_from_slice(&row[..row_bytes]);
            plan.convert_row(&row_scratch, &mut row[..row_bytes], w).map_err(|e| {
                FlowError::from_at_error(ErrorKind::ColorProfileError, "CMS row", &e)
            })?;
        }
    }
    Ok(())
}

/// Tone-map a high-precision (or 8-bit) HDR CICP `PixelBuf` directly to an
/// SDR `RGBA8_SRGB` [`Bitmap`] using ITU-R BT.2446 Method A (`bt2446a`) +
/// OKLch soft gamut compression (`SoftCompress`) and streaming peak measurement.
///
/// Running on the codec's native `U16` / `F32` buffer avoids pre-quantizing
/// 10/12/16-bit PQ or HLG highlights down to 8-bit before tone mapping.
pub fn tone_map_hdr_buf_to_bitmap(
    buf: PixelBuf,
    profile: &SourceProfile,
    has_alpha: bool,
    pulse: Option<&dyn zc::how_far::Pulse>,
) -> Result<Bitmap> {
    let SourceProfile::Cicp { color_primaries, transfer_characteristics, full_range, .. } = profile
    else {
        return Bitmap::from_decoded_pixel_buf(buf, has_alpha);
    };

    let layout = buf.format().layout();
    let src_alpha = if layout.order().has_alpha_slot() {
        let existing = buf.format().color().alpha();
        if existing == AlphaMode::None {
            AlphaMode::Straight
        } else {
            existing
        }
    } else {
        AlphaMode::None
    };

    let cs = if matches!(layout.order(), ChannelOrder::Gray | ChannelOrder::GrayAlpha) {
        let transfer = Transfer::from_cicp(*transfer_characteristics).ok_or_else(|| {
            nerror!(
                ErrorKind::ColorProfileError,
                "Unsupported CICP transfer characteristics code: {}",
                transfer_characteristics
            )
        })?;
        let range = if *full_range { SignalRange::Full } else { SignalRange::Narrow };
        ColorSpace::gray(transfer, range, src_alpha, None)
    } else {
        cicp_color_space(*color_primaries, *transfer_characteristics, *full_range, src_alpha)?
    };

    let relabeled = buf.relabel_color(cs).map_err(|e| {
        FlowError::from_at_error(ErrorKind::ColorProfileError, "HDR relabel color", &e)
    })?;

    let backend = match CmsBackend::default_for_context() {
        #[cfg(feature = "moxcms")]
        CmsBackend::Moxcms => SingleBackend::Moxcms,
        _ => SingleBackend::Lcms,
    };
    let services = backend.color_services();
    let policy = hdr_display_policy(&services);

    let dst_fmt = if has_alpha {
        PixelFormat::RGBA8_SRGB
    } else {
        PixelFormat::new(SampleLayout::RGBA8, ColorSpace::SRGB.with_alpha(AlphaMode::Opaque))
            .map_err(|e| {
                FlowError::from_at_error(ErrorKind::ColorProfileError, "SDR opaque dst", &e)
            })?
    };

    let plan = PixelPlan::build_with_pulse(
        relabeled.format(),
        &dst_fmt,
        &policy,
        PeakSource::Measured,
        pulse,
    )
    .map_err(|e| {
        FlowError::from_at_error(ErrorKind::ColorProfileError, "HDR tone map plan build", &e)
    })?;

    let sdr_buf = plan.execute_with_pulse(&relabeled, pulse).map_err(|e| {
        FlowError::from_at_error(ErrorKind::ColorProfileError, "HDR tone map execute", &e)
    })?;

    Bitmap::from_decoded_pixel_buf(sdr_buf, has_alpha)
}

/// Dispatch a source profile → sRGB transform to the selected native Rust backend.
///
/// If the profile is sRGB, this is a no-op regardless of backend.
/// So is a CMYK ICC profile on non-CMYK data: the profile is ignored, and the image decodes
/// as it does without one.
pub fn transform_to_srgb(frame: &mut Bitmap, profile: &SourceProfile) -> Result<()> {
    if profile.is_srgb() || profile.is_cmyk_icc_on_non_cmyk_data() {
        return Ok(());
    }

    match CmsBackend::default_for_context() {
        CmsBackend::Lcms => transform_with_backend(frame, profile, SingleBackend::Lcms),
        #[cfg(feature = "moxcms")]
        CmsBackend::Moxcms => transform_with_backend(frame, profile, SingleBackend::Moxcms),
        #[cfg(not(feature = "moxcms"))]
        CmsBackend::Moxcms => Err(nerror!(
            ErrorKind::CodecDisabledError,
            "CmsBackend::Moxcms requires enabling the `moxcms` feature"
        )),
        #[cfg(feature = "moxcms")]
        CmsBackend::Both => transform_both(frame, profile),
        #[cfg(not(feature = "moxcms"))]
        CmsBackend::Both => transform_with_backend(frame, profile, SingleBackend::Lcms),
    }
}

#[cfg(feature = "moxcms")]
fn transform_both(frame: &mut Bitmap, profile: &SourceProfile) -> Result<()> {
    let w = frame.w() as usize;
    let h = frame.h() as usize;
    let row_bytes = w * 4;
    let total_bytes = row_bytes * h;

    let mut input_copy = Vec::with_capacity(total_bytes);
    for row in frame.rows() {
        input_copy.extend_from_slice(&row[..row_bytes]);
    }

    transform_with_backend(frame, profile, SingleBackend::Lcms)?;

    let mut lcms_out = Vec::with_capacity(total_bytes);
    for row in frame.rows() {
        lcms_out.extend_from_slice(&row[..row_bytes]);
    }

    for (y, row) in frame.rows_mut().enumerate() {
        let start = y * row_bytes;
        row[..row_bytes].copy_from_slice(&input_copy[start..start + row_bytes]);
    }

    let moxcms_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        transform_with_backend(frame, profile, SingleBackend::Moxcms)
    }));

    match moxcms_result {
        Ok(Ok(())) => {
            let mut max_delta: u8 = 0;
            let mut diff_pixels: usize = 0;
            let mut max_delta_alpha: u8 = 0;
            for (y, row) in frame.rows().enumerate() {
                let l_row = &lcms_out[y * row_bytes..(y + 1) * row_bytes];
                let m_row = &row[..row_bytes];
                for (l_px, m_px) in l_row.as_chunks::<4>().0.iter().zip(m_row.as_chunks::<4>().0) {
                    let dr = l_px[0].abs_diff(m_px[0]);
                    let dg = l_px[1].abs_diff(m_px[1]);
                    let db = l_px[2].abs_diff(m_px[2]);
                    let da = l_px[3].abs_diff(m_px[3]);
                    let rgb_max = dr.max(dg).max(db);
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

    for (y, row) in frame.rows_mut().enumerate() {
        let start = y * row_bytes;
        row[..row_bytes].copy_from_slice(&lcms_out[start..start + row_bytes]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The x86 IIS worker-thread stack reservation (imageflow#737).
    const SMALL_HOST_STACK_BYTES: usize = 256 * 1024;

    /// The SWOP profile the JPEG decoder falls back to for CMYK images.
    static CMYK_ICC: &[u8] = include_bytes!("cmyk.icc");

    /// Building a CMYK LUT transform with pure-Rust `lcms` (and `moxcms` when enabled)
    /// must fit easily on a 256 KB IIS worker thread stack (imageflow#737).
    #[test]
    fn cmyk_transform_builds_on_a_small_stack() {
        let profile = SourceProfile::CmykIcc(CMYK_ICC.to_vec());
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(SMALL_HOST_STACK_BYTES)
                .spawn_scoped(scope, || {
                    build_plan(SingleBackend::Lcms, &profile)?;
                    #[cfg(feature = "moxcms")]
                    build_plan(SingleBackend::Moxcms, &profile)?;
                    Ok::<(), FlowError>(())
                })
                .unwrap()
                .join()
                .unwrap()
        })
        .unwrap();
    }
}
