use crate::for_other_imageflow_crates::preludes::external_without_std::*;
use crate::{Context, Result};

use super::*;
use crate::codecs::cms;
use crate::codecs::source_profile::SourceProfile;
use crate::graphics::bitmaps::{layout_adapt_row_plan, Bitmap, BitmapCompositing};
use crate::io::IoProxy;
use imageflow_types::PixelLayout;
use std::any::Any;
use std::borrow::Cow;

use zc::decode::{
    DecodeRowSink, DynAnimationFrameDecoder, DynDecoderConfig, OwnedAnimationFrame, RowStrip,
    SinkError,
};
use zc::how_far::StopOnly;
use zc::ImageFormat as ZenFormat;
use zc::ImageInfo as ZenImageInfo;
use zc::SharedPulse;

/// Map a zencodec `BoxedError` to a `FlowError`, preserving `OperationTimedOut`,
/// `OperationCancelled`, and `SizeLimitExceeded` whenever reported.
#[track_caller]
pub(crate) fn map_codec_error(
    default_kind: ErrorKind,
    context: &str,
    e: &(dyn std::error::Error + 'static),
) -> FlowError {
    let kind = stopped_error_kind(e)
        .or_else(|| {
            use zc::CodecErrorExt;
            match e.error_category() {
                Some(zc::ErrorCategory::Resource(zc::errors::ResourceError::Limits(_))) => {
                    Some(ErrorKind::SizeLimitExceeded)
                }
                Some(zc::ErrorCategory::Resource(zc::errors::ResourceError::OutOfMemory)) => {
                    Some(ErrorKind::AllocationFailed)
                }
                _ => None,
            }
        })
        .unwrap_or(default_kind);
    FlowError::from_dyn_codec_error(kind, context, e)
}

/// Returns `OperationTimedOut` or `OperationCancelled` when `e` represents a
/// cooperative stop/timeout, else `None`.
pub(crate) fn stopped_error_kind(e: &(dyn std::error::Error + 'static)) -> Option<ErrorKind> {
    use zc::CodecErrorExt;
    #[cfg(feature = "zen-codecs")]
    if let Some(me) = e.downcast_ref::<mozjpeg_rs::Error>() {
        return match me {
            mozjpeg_rs::Error::TimedOut => Some(ErrorKind::OperationTimedOut),
            mozjpeg_rs::Error::Cancelled => Some(ErrorKind::OperationCancelled),
            _ => None,
        };
    }
    match e.error_category() {
        Some(zc::ErrorCategory::Stopped(enough::StopReason::TimedOut)) => {
            Some(ErrorKind::OperationTimedOut)
        }
        Some(zc::ErrorCategory::Stopped(_)) => Some(ErrorKind::OperationCancelled),
        _ => None,
    }
}

/// True when `e` (or a cause in its chain) represents a cancellation or timeout.
pub(crate) fn codec_error_is_stopped(e: &(dyn std::error::Error + 'static)) -> bool {
    stopped_error_kind(e).is_some()
}

/// True if `info`'s embedded ICC profile declares a color space incompatible
/// with the JPEG's decoded channel count (e.g. a CMYK ICC profile embedded in
/// a 3-channel YCbCr or 1-channel Grayscale JPEG, imageflow#737).
fn icc_mismatches_jpeg_channels(info: &ZenImageInfo) -> bool {
    let Some(icc) = info.source_color.icc_profile.as_deref() else {
        return false;
    };
    let Some(icc_cs) = zenpixels::IccColorSpace::from_icc(icc) else {
        return false;
    };
    match (info.source_color.channel_count, info.has_alpha) {
        (Some(4), false) => icc_cs != zenpixels::IccColorSpace::Cmyk,
        (Some(3), _) => icc_cs != zenpixels::IccColorSpace::Rgb,
        (Some(1), _) => icc_cs != zenpixels::IccColorSpace::Gray,
        _ => false,
    }
}

/// Fallback CMYK ICC profile used when a CMYK JPEG has no embedded profile.
/// Same profile used by the mozjpeg (C) decoder path for consistent output.
static FALLBACK_CMYK_PROFILE: &[u8] = include_bytes!("cmyk.icc");

/// Whether this format supports EXIF or container orientation metadata.
fn has_exif_orientation(fmt: ZenFormat) -> bool {
    matches!(
        fmt,
        ZenFormat::Jpeg
            | ZenFormat::Jxl
            | ZenFormat::WebP
            | ZenFormat::Png
            | ZenFormat::Avif
            | ZenFormat::Tiff
            | ZenFormat::Dng
            | ZenFormat::Raw
    )
}

/// Whether this format can produce CMYK source data (needing ICC-based conversion).
/// JPEG is the only zen codec today that can decode CMYK.
fn may_have_cmyk(fmt: ZenFormat) -> bool {
    matches!(fmt, ZenFormat::Jpeg)
}

/// Whether to always use the frame decoder path (even for single-frame files).
/// True for GIF because its probe can't detect animation status.
fn always_use_frame_decoder(fmt: ZenFormat) -> bool {
    matches!(fmt, ZenFormat::Gif)
}

/// Whether the format's buffered Decode::decode is faster than push_decode.
///
/// Previously true for JPEG because push_decode used sequential ScanlineReader.
/// Now false: zenjpeg's push_decode routes through `push_decoder_direct` →
/// `decode_into()` which uses the fused streaming BGRA path and writes
/// directly into the bitmap sink — zero intermediate buffer, zero extra copy.
/// The old `into_decoder().decode()` path allocated its own output buffer then
/// memcpy'd into the bitmap, costing an extra 64 MB at 4096².
/// Whether the format's buffered Decode::decode is faster than push_decode.
///
/// True for JPEG: push_decoder_direct has stride/output issues that cause
/// visual corruption when writing into SIMD-aligned bitmaps (159 test
/// failures). Until zenjpeg's push_decode path fully supports strided
/// output and matches the buffered path's metadata/orientation handling,
/// JPEG stays on the buffered path. The fused BGRA streaming kernel is
/// still active via Decoder::decode() → streaming_output_format.
///
/// TODO: investigate push_decoder_direct failures and switch JPEG to
/// push_decode for zero-copy bitmap writes.
fn prefers_buffered_decode(fmt: ZenFormat) -> bool {
    matches!(
        fmt,
        ZenFormat::Jpeg | ZenFormat::Tiff | ZenFormat::Ico | ZenFormat::Dng | ZenFormat::Raw
    )
}

/// Unified decoder for all zen codec formats.
///
/// Uses zencodec dyn dispatch for all formats (JPEG, PNG, WebP, GIF, AVIF
/// JXL). Each format provides a DynDecoderConfig; the single-frame path uses
/// push_decode for zero-copy row streaming into the graph bitmap.
pub struct ZenDecoder {
    config: Box<dyn DynDecoderConfig>,
    io: IoProxy,
    data: Option<Vec<u8>>,
    cached_info: Option<ZenImageInfo>,
    // Persistent frame decoder for animation
    frame_dec: Option<Box<dyn DynAnimationFrameDecoder>>,
    frame_index: u32,
    // Cumulative decoded pixels accounted across frames for max_total_file_pixels
    decoded_pixels_total: u64,
    // Peeked next frame (used for has_more_frames detection)
    peeked_frame: Option<OwnedAnimationFrame>,
    // Animation metadata from last decoded frame (`Some(ms)` after decoding an animation frame).
    last_delay_ms: Option<u32>,
    loop_count: Option<u32>,
    // Decoder options
    ignore_color_profile: bool,
    ignore_color_profile_errors: bool,
    honor_gama_chrm: bool,
    honor_gama_only: bool,
    ignore_exif_orientation: bool,
    // Cached max_threads-sized rayon pool, reused across animation frames so the
    // codec's internal par_iter is bounded without re-spawning a pool per frame.
    // Rebuilt lazily whenever the active job's `max_threads` changes.
    thread_pool_threads: Option<u32>,
    thread_pool: Option<rayon::ThreadPool>,
    // Image format (provides extension, mime type, animation support)
    format: ZenFormat,
    // Whether has_more_frames is known
    has_more: Option<bool>,
    // Target frame index for SelectFrame command
    target_frame: Option<u32>,
    // Opt-in neural JPEG artifact restoration mode (`DecoderCommand::RestoreJpeg`)
    jpeg_restoration: Option<s::JpegRestorationMode>,
}

/// Map imageflow `ExecutionSecurity` decode caps → zencodec `ResourceLimits`
/// for decode jobs. Returns `None` when no decode-relevant limit is configured.
///
/// Dimension/megapixel caps (`max_decode_size` / `max_frame_size`) set
/// `max_pixels`, `max_width`, and `max_height` only — NOT `max_memory_bytes`.
/// Codec working-set RAM caps come from `MemBudgetPolicy::byte_ceiling()`
/// (applied in `ZenDecoder::read_frame`) and each codec's own safe default
/// (`zenraw`'s 1 GiB default, `zentiff`'s `DEFAULT_MAX_MEMORY`), so
/// high-working-set decoders (f32 RAW development, 16-bit/f32 TIFF, HDR) are
/// not falsely rejected at 4 B/px.
pub(crate) fn decode_limits_from_security(
    security: &imageflow_types::ExecutionSecurity,
) -> Option<zc::ResourceLimits> {
    let frame = security.max_decode_size.as_ref().or(security.max_frame_size.as_ref());
    let sequential = security.max_threads == Some(1);
    if frame.is_none()
        && security.max_input_file_bytes.is_none()
        && security.max_total_file_pixels.is_none()
        && !sequential
    {
        return None;
    }
    let mut limits = zc::ResourceLimits::default();
    if let Some(f) = frame {
        let max_pixels = (f.megapixels as f64 * 1_000_000.0) as u64;
        limits.max_pixels = Some(max_pixels);
        limits.max_width = Some(f.w);
        limits.max_height = Some(f.h);
    }
    if let Some(bytes) = security.max_input_file_bytes {
        limits.max_input_bytes = Some(bytes as u64);
    }
    if let Some(pixels) = security.max_total_file_pixels {
        limits.max_total_pixels = Some(pixels);
    }
    if sequential {
        limits = limits.with_threading(zc::ThreadingPolicy::Sequential);
    }
    Some(limits)
}

/// Map imageflow `ExecutionSecurity` encode caps → zencodec `ResourceLimits`
/// for encode jobs. Returns `None` when no encode-relevant limit is configured.
///
/// Dimension/megapixel caps (`max_encode_size` / `max_frame_size`) set
/// `max_pixels`, `max_width`, and `max_height` only — NOT `max_memory_bytes`.
/// Codec working-set RAM caps come from `MemBudgetPolicy::byte_ceiling()` in
/// [`encode_limits_capped`], so multi-megapixel encodes (e.g. `zenpng`, whose
/// calibrated working set is >4 B/px) are not falsely rejected at 3–4 MP under
/// a 100 MP frame limit.
pub(crate) fn encode_limits_from_security(
    security: &imageflow_types::ExecutionSecurity,
) -> Option<zc::ResourceLimits> {
    let frame = security.max_encode_size.as_ref().or(security.max_frame_size.as_ref());
    let sequential = security.max_threads == Some(1);
    if frame.is_none() && !sequential {
        return None;
    }
    let mut limits = zc::ResourceLimits::default();
    if let Some(f) = frame {
        let max_pixels = (f.megapixels as f64 * 1_000_000.0) as u64;
        limits.max_pixels = Some(max_pixels);
        limits.max_width = Some(f.w);
        limits.max_height = Some(f.h);
    }
    if sequential {
        limits = limits.with_threading(zc::ThreadingPolicy::Sequential);
    }
    Some(limits)
}

/// `encode_limits_from_security`, additionally capping `max_memory_bytes` to the
/// `MemBudgetPolicy` ceiling minus the exact `w·h·4` source buffer (the per-stage
/// runtime backstop beneath the pre-flight estimate gate).
pub(crate) fn encode_limits_capped(
    security: &imageflow_types::ExecutionSecurity,
    w: u32,
    h: u32,
) -> Option<zc::ResourceLimits> {
    let mut limits = encode_limits_from_security(security);
    if let Some(ceiling) = security.mem_budget_policy.as_ref().and_then(|p| p.byte_ceiling()) {
        let buffer = (w as u64).saturating_mul(h as u64).saturating_mul(4);
        let cap = ceiling.saturating_sub(buffer).max(1);
        let l = limits.get_or_insert_with(zc::ResourceLimits::default);
        l.max_memory_bytes = Some(l.max_memory_bytes.map_or(cap, |m| m.min(cap)));
    }
    limits
}

/// Run `f` inside a freshly-built `max_threads`-sized rayon pool so the codec's
/// internal `par_iter` is bounded to that thread count; runs on the ambient pool
/// when unset or when pool construction fails. `f` and its return must be `Send`.
/// `DynDecodeJob`/`DynDecoder` are NOT `Send`, but a single-frame decode is still
/// bounded here by BUILDING the job+decoder *inside* `f`, so only the `Send`
/// config/data/output cross the pool boundary. For repeated calls (animation
/// frames) cache the pool with `build_pool` + `install_pooled` instead, so it is
/// spawned once rather than per frame.
pub(crate) fn run_pooled<R: Send>(max_threads: Option<u32>, f: impl FnOnce() -> R + Send) -> R {
    install_pooled(&build_pool(max_threads), f)
}

/// Build a `max_threads`-sized rayon pool (`None` ⇒ use the ambient pool). Cache
/// the result and reuse it via `install_pooled` across many calls — e.g. per-frame
/// animation decode/encode — so the pool is spawned once, not per call.
pub(crate) fn build_pool(max_threads: Option<u32>) -> Option<rayon::ThreadPool> {
    match max_threads {
        Some(n) if n >= 1 => rayon::ThreadPoolBuilder::new().num_threads(n as usize).build().ok(),
        _ => None,
    }
}

/// Run `f` on `pool` if present, else on the ambient pool. `f`/`R` must be `Send`.
pub(crate) fn install_pooled<R: Send>(
    pool: &Option<rayon::ThreadPool>,
    f: impl FnOnce() -> R + Send,
) -> R {
    match pool {
        Some(p) => p.install(f),
        None => f(),
    }
}

/// Pre-flight memory gate for one codec stage: the codec's working-set estimate
/// plus the EXACT BGRA frame buffer (`w·h·4`). Returns the violated
/// `(assertion, limit, actual)` when a present `MemBudgetPolicy` estimate
/// threshold is exceeded, else `Ok(())`. Codecs without a real estimator return
/// `unknown()` (all `None`) → treated as a zero working set, so only the exact
/// buffer is gated until real estimators ship. `peak = max(decode_peak,
/// encode_peak) + buffer` is enforced by each stage checking `codec_peak +
/// buffer` against the same policy (the peak lands at whichever stage is larger).
pub(crate) fn check_stage_memory(
    policy: &imageflow_types::MemBudgetPolicy,
    codec_est: &zc::estimate::ResourceEstimate,
    w: u32,
    h: u32,
) -> std::result::Result<(), (&'static str, u64, u64)> {
    let buffer_bytes = (w as u64).saturating_mul(h as u64).saturating_mul(4);
    let codec_avg = codec_est.peak_memory_bytes_est().unwrap_or(0);
    let codec_max = codec_est.peak_memory_bytes_max().unwrap_or(codec_avg);
    let peak_avg = codec_avg.saturating_add(buffer_bytes);
    let peak_max = codec_max.saturating_add(buffer_bytes);
    match policy.check_estimates(peak_avg, peak_max) {
        Some(v) => Err(v),
        None => Ok(()),
    }
}

impl ZenDecoder {
    fn new_zencodec(
        c: &Context,
        config: Box<dyn DynDecoderConfig>,
        io: IoProxy,
        format: ZenFormat,
    ) -> Self {
        ZenDecoder {
            config,
            io,
            data: None,
            cached_info: None,
            frame_dec: None,
            frame_index: 0,
            decoded_pixels_total: 0,
            peeked_frame: None,
            last_delay_ms: None,
            loop_count: None,
            ignore_color_profile: false,
            ignore_color_profile_errors: false,
            honor_gama_chrm: true,
            honor_gama_only: false,
            ignore_exif_orientation: false,
            thread_pool_threads: c.current_security().max_threads,
            thread_pool: build_pool(c.current_security().max_threads),
            format,
            has_more: None,
            target_frame: None,
            jpeg_restoration: None,
        }
    }

    /// Rebuild the cached rayon pool if the active job's `max_threads` changed
    /// since the decoder was constructed (e.g. a later job on a cached decoder
    /// tightened `max_threads`).
    fn refresh_thread_pool(&mut self, max_threads: Option<u32>) {
        if self.thread_pool_threads != max_threads {
            self.thread_pool = build_pool(max_threads);
            self.thread_pool_threads = max_threads;
        }
    }

    /// Codec working-set estimate (excludes the RGBA frame buffer) for decoding
    /// into `w×h`. Returns `unknown()` (zeros) until the codec ships an estimator;
    /// used by `v1/estimate` to mirror the run-path decode memory gate.
    pub(crate) fn estimate_decode(
        &self,
        env: &zc::estimate::ComputeEnvironment,
        w: u32,
        h: u32,
    ) -> zc::estimate::ResourceEstimate {
        let chars =
            zc::estimate::ImageCharacteristics::new(w, h, zenpixels::PixelFormat::RGBA8_SRGB);
        self.config.estimate_decode_resources(&chars, env)
    }

    #[cfg(feature = "zen-codecs")]
    pub fn create_jpeg(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        // CmykHandling::Passthrough — emit raw inverted CMYK bytes
        // (`ChannelOrder::CmykInverted`) for 4-component JPEGs instead of
        // applying zenjpeg's internal CMYK→RGB matrix. The CMS stage (`lcms`)
        // then applies the source ICC profile (or bundled fallback CMYK profile)
        // for an accurate conversion. No effect on 3-component JPEGs.
        let config = zenjpeg::JpegDecoderConfig::new()
            .with_cmyk_handling(zenjpeg::CmykHandling::Passthrough);
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::Jpeg))
    }

    #[cfg(feature = "zen-codecs")]
    pub fn create_webp(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        let config = zenwebp::zencodec::WebpDecoderConfig::new();
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::WebP))
    }

    #[cfg(feature = "zen-codecs")]
    pub fn create_png(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        let config = zenpng::PngDecoderConfig::new();
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::Png))
    }

    #[cfg(feature = "gif")]
    pub fn create_gif(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        let config = zengif::GifDecoderConfig::new();
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::Gif))
    }

    #[cfg(feature = "zen-codecs")]
    pub fn create_avif(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        let config = zenavif::AvifDecoderConfig::new();
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::Avif))
    }

    #[cfg(feature = "zen-codecs")]
    pub fn create_jxl(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        let config = zenjxl::JxlDecoderConfig::new();
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::Jxl))
    }

    #[cfg(feature = "bmp")]
    pub fn create_bmp(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        let config = zenbitmaps::BmpDecoderConfig::new();
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::Bmp))
    }

    #[cfg(feature = "ico")]
    pub fn create_ico(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        let config = zenbitmaps::IcoDecoderConfig::new();
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::Ico))
    }

    #[cfg(feature = "tiff")]
    pub fn create_tiff(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        let config = zentiff::codec::TiffDecoderCodecConfig::new();
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::Tiff))
    }

    #[cfg(feature = "raw")]
    pub fn create_dng(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        let config = zenraw::RawDecoderConfig::from_config(
            zenraw::RawDecodeConfig::new().with_output(zenraw::OutputMode::DevelopU8),
        );
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::Dng))
    }

    #[cfg(feature = "raw")]
    pub fn create_raw(c: &Context, io: IoProxy, _io_id: i32) -> Result<Self> {
        let config = zenraw::RawDecoderConfig::from_config(
            zenraw::RawDecodeConfig::new().with_output(zenraw::OutputMode::DevelopU8),
        );
        Ok(Self::new_zencodec(c, Box::new(config), io, ZenFormat::Raw))
    }

    fn decode_error_kind(&self) -> ErrorKind {
        match self.format {
            ZenFormat::Gif => ErrorKind::GifDecodingError,
            _ => ErrorKind::ImageDecodingError,
        }
    }

    /// Apply opt-in neural JPEG restoration configured via `DecoderCommand::RestoreJpeg`.
    /// No-op for non-JPEG formats or `JpegRestorationMode::Off`.
    fn apply_jpeg_restoration(&mut self, c: &Context) -> Result<()> {
        let Some(mode) = self.jpeg_restoration else {
            return Ok(());
        };
        if matches!(mode, s::JpegRestorationMode::Off) || self.format != ZenFormat::Jpeg {
            return Ok(());
        }
        if c.current_security().allow_jpeg_restoration == Some(false) {
            return Err(nerror!(
                ErrorKind::InvalidOperation,
                "JPEG artifact restoration is disabled by ExecutionSecurity.allow_jpeg_restoration"
            )
            .with_reason("jpeg_restoration_denied"));
        }
        #[cfg(not(all(feature = "zen-codecs", feature = "zensr")))]
        {
            let _ = mode;
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "JPEG artifact restoration requires the 'zensr' and 'zen-codecs' features"
            )
            .with_reason("feature_disabled"));
        }
        #[cfg(all(feature = "zen-codecs", feature = "zensr"))]
        {
            let restoration = match mode {
                s::JpegRestorationMode::Fast => zenjpeg::decoder::Restoration::fast(),
                s::JpegRestorationMode::Smart => zenjpeg::decoder::Restoration::smart(),
                s::JpegRestorationMode::Off => unreachable!(),
                other => {
                    return Err(nerror!(
                        ErrorKind::InvalidArgument,
                        "Unsupported JpegRestorationMode: {:?}",
                        other
                    ));
                }
            };
            let config = zenjpeg::JpegDecoderConfig::new()
                .with_cmyk_handling(zenjpeg::CmykHandling::Passthrough)
                .with_restoration(restoration);
            self.config = Box::new(config);
            Ok(())
        }
    }

    /// Ensure input bytes are available, either from a memory-backed IoProxy
    /// (zero-copy) or by buffering a file-backed IoProxy into self.data, while
    /// enforcing the active job's `max_input_file_bytes`.
    fn ensure_data_available(&mut self, c: &Context) -> Result<()> {
        let max_bytes = c.current_security().max_input_file_bytes;
        // Memory-backed: bytes are already accessible via try_peek_all()
        if let Some(slice) = self.io.try_peek_all() {
            if let Some(limit) = max_bytes
                && slice.len() > limit
            {
                let details = s::json_messages::ErrorDetails::new(
                    ErrorCategory::ArgumentInvalid.to_imageflow_category_code(),
                )
                .with_reason("input_bytes_exceeded")
                .with_direction("decode")
                .with_limit_actual(limit as u64, slice.len() as u64);
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "Input stream is {} bytes, exceeding max_input_file_bytes of {} bytes",
                    slice.len(),
                    limit
                )
                .with_details(details));
            }
            return Ok(());
        }
        // File-backed: read into self.data (bounded when max_input_file_bytes is set)
        if self.data.is_none() {
            let mut bytes = Vec::with_capacity(8192);
            if let Some(limit) = max_bytes {
                let n = std::io::Read::by_ref(&mut self.io)
                    .take((limit as u64).saturating_add(1))
                    .read_to_end(&mut bytes)
                    .map_err(FlowError::from_decoder)?;
                if n > limit {
                    let details = s::json_messages::ErrorDetails::new(
                        ErrorCategory::ArgumentInvalid.to_imageflow_category_code(),
                    )
                    .with_reason("input_bytes_exceeded")
                    .with_direction("decode")
                    .with_limit_actual(limit as u64, n as u64);
                    return Err(nerror!(
                        ErrorKind::SizeLimitExceeded,
                        "Input stream exceeds max_input_file_bytes of {} bytes",
                        limit
                    )
                    .with_details(details));
                }
            } else {
                self.io.read_to_end(&mut bytes).map_err(FlowError::from_decoder)?;
            }
            self.data = Some(bytes);
        } else if let Some(limit) = max_bytes
            && let Some(ref bytes) = self.data
            && bytes.len() > limit
        {
            let details = s::json_messages::ErrorDetails::new(
                ErrorCategory::ArgumentInvalid.to_imageflow_category_code(),
            )
            .with_reason("input_bytes_exceeded")
            .with_direction("decode")
            .with_limit_actual(limit as u64, bytes.len() as u64);
            return Err(nerror!(
                ErrorKind::SizeLimitExceeded,
                "Input stream is {} bytes, exceeding max_input_file_bytes of {} bytes",
                bytes.len(),
                limit
            )
            .with_details(details));
        }
        Ok(())
    }

    /// Get a reference to the input bytes. For memory-backed IoProxy this is
    /// zero-copy; for file-backed, returns the buffered data.
    /// Must call ensure_data_available() first.
    fn data_slice(&self) -> &[u8] {
        self.io.try_peek_all().unwrap_or_else(|| {
            self.data.as_ref().expect("ensure_data_available not called").as_slice()
        })
    }

    /// Get owned input bytes for animation decoder (which needs ownership).
    /// For memory-backed IoProxy, copies the bytes. For file-backed, takes
    /// the already-buffered Vec.
    fn take_data_owned(&mut self) -> Vec<u8> {
        if let Some(data) = self.data.take() {
            data
        } else if let Some(slice) = self.io.try_peek_all() {
            slice.to_vec()
        } else {
            panic!("ensure_data_available not called")
        }
    }

    /// Enforce `max_total_file_pixels` inside Imageflow itself (independent of
    /// whether the underlying codec honors `ResourceLimits::max_total_pixels`).
    fn check_total_file_pixels(&self, c: &Context, next_frame_pixels: u64) -> Result<u64> {
        let projected = self.decoded_pixels_total.saturating_add(next_frame_pixels);
        if let Some(limit) = c.current_security().max_total_file_pixels
            && projected > limit
        {
            return Err(nerror!(
                ErrorKind::SizeLimitExceeded,
                "Cumulative decoded pixels ({}) exceeds max_total_file_pixels ({})",
                projected,
                limit
            ));
        }
        Ok(projected)
    }

    fn ensure_info_probed(&mut self, c: &Context) -> Result<()> {
        return_if_cancelled!(c);
        self.ensure_data_available(c)?;
        if self.cached_info.is_none() {
            #[cfg(feature = "tiff")]
            if self.format == ZenFormat::Tiff
                && let Some(target) = self.target_frame
            {
                let data = self.data_slice();
                let info = probe_tiff_page_info(data, target, c)?;
                self.cached_info = Some(info);
                return Ok(());
            }
            #[cfg(feature = "ico")]
            if self.format == ZenFormat::Ico
                && let Some(target) = self.target_frame
            {
                let data = self.data_slice();
                let ico = zenbitmaps::ico::Ico::parse(data)
                    .map_err(|e| map_codec_error(ErrorKind::ImageDecodingError, "ico parse", &e))?;
                let count = u32::from(ico.entry_count());
                if target >= count {
                    return Err(nerror!(
                        ErrorKind::InvalidArgument,
                        "Requested frame {} out of range (image has {} frames)",
                        target,
                        count
                    ));
                }
            }
            let data = self.data_slice();
            let mut job = self.config.dyn_job();
            if let Some(limits) = decode_limits_from_security(c.current_security()) {
                job.set_limits(limits);
            }
            job.set_pulse(SharedPulse::new(StopOnly::new(c.cancellation_token())));
            let err_kind = self.decode_error_kind();
            let info = job.probe(data).map_err(|e| {
                map_codec_error(err_kind, &format!("{} probe", self.format.extension()), &*e)
            })?;
            self.cached_info = Some(info);
        }
        Ok(())
    }

    /// Extract SourceProfile from zencodec-types ImageInfo for CMS.
    fn source_profile_from_info(&self, info: &ZenImageInfo) -> SourceProfile {
        // CMYK JPEGs: zenjpeg emits raw CMYK bytes (PixelDescriptor::CMYK8) when
        // cmyk_output_raw is enabled. Route to CmykIcc so the CMS stage applies
        // the embedded ICC profile (or a fallback CMYK profile) for accurate
        // conversion to sRGB. CMYK always needs color management — we apply it
        // even when ignore_color_profile is set, matching the mozjpeg (C) path.
        if may_have_cmyk(self.format)
            && info.source_color.channel_count == Some(4)
            && !info.has_alpha
        {
            let icc = info
                .source_color
                .icc_profile
                .as_ref()
                .map(|p| p.to_vec())
                .unwrap_or_else(|| FALLBACK_CMYK_PROFILE.to_vec());
            return SourceProfile::CmykIcc(icc);
        }

        if self.ignore_color_profile {
            return SourceProfile::Srgb;
        }

        // PNG 3rd Edition color management: zencodec's generic ImageInfo does
        // not carry raw sRGB/gAMA/cHRM chunks or distinguish indexed (type 3)
        // from grayscale (type 0). Probe PNG header chunks directly so ZenPng
        // matches ImageRsPng / LibPng precedence and honor_gama_* commands.
        #[cfg(feature = "zen-codecs")]
        if self.format == ZenFormat::Png
            && let Ok(png_info) = zenpng::probe(self.data_slice())
        {
            let mut profile = SourceProfile::from_zenpng_info(&png_info, self.honor_gama_only);
            if !self.honor_gama_chrm {
                profile = profile.without_gama_chrm();
            }
            return profile;
        }

        let cicp_profile = info.source_color.cicp.map(|cicp| {
            if cicp.color_primaries == 1 && cicp.transfer_characteristics == 13 {
                SourceProfile::Srgb
            } else {
                SourceProfile::Cicp {
                    color_primaries: cicp.color_primaries,
                    transfer_characteristics: cicp.transfer_characteristics,
                    matrix_coefficients: cicp.matrix_coefficients,
                    full_range: cicp.full_range,
                }
            }
        });
        let icc_profile = info.source_color.icc_profile.as_ref().and_then(|icc| {
            let is_gray = match zenpixels::IccColorSpace::from_icc(icc) {
                Some(zenpixels::IccColorSpace::Gray) => true,
                Some(_) => false,
                None => info.source_color.channel_count == Some(1),
            };
            if is_gray {
                // Grayscale ICC profile on a multi-channel color image (e.g.
                // YCbCr JPEG with embedded GRAY ICC): applying a gray→sRGB
                // transform to RGB pixels would silently corrupt colors. Match
                // mozjpeg_decoder.rs and skip it.
                if info.source_color.channel_count.is_some_and(|ch| ch >= 3) {
                    return None;
                }
                Some(SourceProfile::IccProfileGray(icc.to_vec()))
            } else {
                Some(SourceProfile::IccProfile(icc.to_vec()))
            }
        });

        match info.source_color.color_authority {
            zc::color::ColorAuthority::Cicp => {
                if let Some(p) = cicp_profile {
                    return p;
                }
                if let Some(p) = icc_profile {
                    return p;
                }
            }
            _ => {
                if let Some(p) = icc_profile {
                    return p;
                }
                if let Some(p) = cicp_profile {
                    return p;
                }
            }
        }

        SourceProfile::Srgb
    }

    /// Return a `DecodePolicy` that skips ICC extraction inside `zenjpeg` when
    /// imageflow has already probed the ICC profile and either the caller asked
    /// to ignore ICC errors/profiles or the profile's color space contradicts
    /// the JPEG's channels (e.g., CMYK ICC on RGB/Grayscale JPEG, imageflow#737).
    /// Leaving ICC enabled on valid/XYB JPEGs preserves XYB inversion.
    fn decode_policy_for(&self, info: &ZenImageInfo) -> Option<zc::decode::DecodePolicy> {
        if self.format == ZenFormat::Jpeg
            && (self.ignore_color_profile
                || self.ignore_color_profile_errors
                || icc_mismatches_jpeg_channels(info))
        {
            Some(zc::decode::DecodePolicy::none().with_allow_icc(false))
        } else {
            None
        }
    }

    /// Create a DynDecodeJob with the given per-job resource limits and a fresh
    /// per-invocation cancellation pulse from `c`.
    fn make_job(
        &self,
        c: &Context,
        limits: Option<zc::ResourceLimits>,
    ) -> Box<dyn zc::decode::DynDecodeJob<'_> + '_> {
        let mut job = self.config.dyn_job();
        if let Some(limits) = limits {
            job.set_limits(limits);
        }
        job.set_pulse(SharedPulse::new(StopOnly::new(c.cancellation_token())));
        job
    }

    /// Run a buffered `into_decoder().decode()` inside the bounded thread pool.
    fn decode_buffered(
        &self,
        c: &Context,
        data: &[u8],
        limits: Option<zc::ResourceLimits>,
        decode_policy: Option<zc::decode::DecodePolicy>,
        preferred: &[zenpixels::PixelFormat],
        prior_push_err: Option<FlowError>,
    ) -> Result<zc::decode::DecodeOutput> {
        let ext = self.format.extension();
        let config = &self.config;
        let pulse = SharedPulse::new(StopOnly::new(c.cancellation_token()));
        run_pooled(c.current_security().max_threads, move || {
            let mut job = config.dyn_job();
            if let Some(l) = limits {
                job.set_limits(l);
            }
            job.set_pulse(pulse);
            if let Some(p) = decode_policy {
                let _ = job.try_set_policy(p);
            }
            job.into_decoder(Cow::Borrowed(data), preferred)?.decode()
        })
        .map_err(|e| {
            let mut err =
                map_codec_error(ErrorKind::ImageDecodingError, &format!("{ext} decode"), &*e);
            if let Some(pe) = prior_push_err {
                err.message.push_str("\n  prior push_decode error: ");
                err.message.push_str(&pe.message);
            }
            err
        })
    }
}

// ─── BitmapRowSink ───────────────────────────────────────────────────────────

/// Row sink that writes decoded strips directly into a bitmap's RGBA strided buffer.
///
/// For 8-bit 4bpp formats (RGBA, BGRA): writes directly into the bitmap buffer
/// using the bitmap stride. BGRA is swizzled to RGBA in `finish()`.
///
/// For 8-bit non-4bpp formats (RGB, Gray): uses a temporary buffer per strip,
/// then converts into the bitmap with pixel expansion.
///
/// Non-U8 formats (e.g., 16-bit RGB) are rejected in `begin()` before any
/// decode work happens. The caller falls back to `into_decoder` with format
/// negotiation.
struct BitmapRowSink<'a> {
    data: &'a mut [u8],
    stride: usize,
    width: u32,
    height: u32,
    temp: Vec<u8>,
    /// True for 4bpp U8 (RGBA/BGRA) — writes directly into bitmap.
    is_4bpp: bool,
    /// True if output is BGRA and needs RGBA swizzle in finish().
    needs_swizzle: bool,
    /// Row converter for non-4bpp strips (`RGB8`, `BGR8`, `GRAY8`, `GRAYA8`, etc.).
    row_plan: Option<zenpixels_convert::RowPlan>,
    /// Metadata of the previous non-4bpp strip (for deferred conversion).
    prev_strip: Option<StripMeta>,
}

#[derive(Clone, Copy)]
struct StripMeta {
    y: u32,
    height: u32,
    width: u32,
    bpp: usize,
}

impl BitmapRowSink<'_> {
    fn new(data: &mut [u8], stride: usize) -> BitmapRowSink<'_> {
        BitmapRowSink {
            data,
            stride,
            width: 0,
            height: 0,
            temp: Vec::new(),
            is_4bpp: false,
            needs_swizzle: false,
            row_plan: None,
            prev_strip: None,
        }
    }

    /// Convert a non-4bpp U8 strip from `self.temp` into the bitmap via `RowPlan`.
    fn convert_strip(&mut self, meta: StripMeta) -> std::result::Result<(), SinkError> {
        let plan = self
            .row_plan
            .as_ref()
            .ok_or_else(|| SinkError::from("BitmapRowSink convert_strip called without RowPlan"))?;
        let src_stride = meta.width as usize * meta.bpp;
        let dst_row_bytes = meta.width as usize * 4;

        for row in 0..meta.height as usize {
            let src_start = row * src_stride;
            let dst_start = (meta.y as usize + row) * self.stride;
            plan.convert_row(
                &self.temp[src_start..src_start + src_stride],
                &mut self.data[dst_start..dst_start + dst_row_bytes],
                meta.width,
            )
            .map_err(|e| SinkError::from(format!("BitmapRowSink RowPlan: {}", e.full_trace())))?;
        }
        Ok(())
    }
}

impl DecodeRowSink for BitmapRowSink<'_> {
    fn begin(
        &mut self,
        width: u32,
        height: u32,
        format: zenpixels::PixelFormat,
    ) -> std::result::Result<(), SinkError> {
        let layout = format.layout();
        if layout.sample() != zenpixels::SampleType::U8
            || matches!(
                layout.order(),
                zenpixels::ChannelOrder::Cmyk | zenpixels::ChannelOrder::CmykInverted
            )
            || format.color().alpha() == zenpixels::AlphaMode::Premultiplied
        {
            return Err(
                format!("BitmapRowSink requires straight U8 pixels, got {:?}", format).into()
            );
        }
        self.width = width;
        self.height = height;
        self.is_4bpp = layout.bytes_per_pixel() == 4;
        self.needs_swizzle =
            matches!(layout.order(), zenpixels::ChannelOrder::Bgra | zenpixels::ChannelOrder::Bgrx);
        self.row_plan = if self.is_4bpp {
            None
        } else {
            Some(
                layout_adapt_row_plan(&format)
                    .map_err(|e| SinkError::from(format!("BitmapRowSink plan: {e}")))?,
            )
        };
        Ok(())
    }

    fn max_buffer_rows(&self) -> core::num::NonZeroU32 {
        if self.is_4bpp {
            core::num::NonZeroU32::MAX
        } else {
            // Stream non-4bpp formats (RGB8/Gray8/GrayA8) in small strips so
            // `self.temp` stays cache-sized instead of allocating a full-frame
            // intermediate buffer.
            core::num::NonZeroU32::new(64).unwrap()
        }
    }

    fn provide_next_buffer(
        &mut self,
        strip: RowStrip,
        format: &zenpixels::PixelFormat,
    ) -> std::result::Result<zenpixels::PixelViewMut<'_>, SinkError> {
        let RowStrip { y, width, height } = strip;
        // Bounds check: ensure strip fits within allocated bitmap
        let end_row = y as usize + height as usize;
        if end_row > self.height as usize || width as usize > self.width as usize {
            return Err(format!(
                "strip y={y} h={height} w={width} exceeds bitmap {}x{}",
                self.width, self.height
            )
            .into());
        }

        if self.is_4bpp {
            // 4bpp (BGRA/RGBA): write directly into bitmap at the correct row offset.
            let row_bytes = width as usize * 4;
            let row_start = y as usize * self.stride;
            let needed =
                if height > 0 { (height as usize - 1) * self.stride + row_bytes } else { 0 };
            if row_start + needed > self.data.len() {
                return Err(format!(
                    "strip at y={y} needs {} bytes but bitmap has {}",
                    row_start + needed,
                    self.data.len()
                )
                .into());
            }
            let slice = &mut self.data[row_start..row_start + needed];
            PixelViewMut::new(slice, width, height, self.stride, format.clone()).map_err(
                |e| -> SinkError {
                    format!(
                        "BitmapRowSink 4bpp strip y={y} w={width} h={height}: {}",
                        e.full_trace()
                    )
                    .into()
                },
            )
        } else {
            // Non-4bpp U8: convert the previous strip before reusing temp buffer
            if let Some(meta) = self.prev_strip.take() {
                self.convert_strip(meta)?;
            }

            let layout = format.layout();
            let bpp = layout.bytes_per_pixel();
            let src_stride = width as usize * bpp;
            let needed = height as usize * src_stride;
            self.temp.resize(needed, 0);

            self.prev_strip = Some(StripMeta { y, height, width, bpp });

            PixelViewMut::new(&mut self.temp, width, height, src_stride, format.clone()).map_err(
                |e| -> SinkError {
                    format!(
                        "BitmapRowSink temp strip y={y} w={width} h={height}: {}",
                        e.full_trace()
                    )
                    .into()
                },
            )
        }
    }

    fn finish(&mut self) -> std::result::Result<(), SinkError> {
        // Flush last non-4bpp strip
        if let Some(meta) = self.prev_strip.take() {
            self.convert_strip(meta)?;
        }
        // Swizzle BGRA→RGBA in-place
        if self.needs_swizzle {
            let _ = garb::bytes::rgba_to_bgra_inplace_strided(
                self.data,
                self.width as usize,
                self.height as usize,
                self.stride,
            );
        }
        Ok(())
    }
}

// ─── Decoder trait impl ──────────────────────────────────────────────────────

use zenpixels::PixelViewMut;

/// Inspect a RIFF WebP bitstream to determine whether it uses lossless `VP8L`
/// coding (matching libwebp's `WebPGetFeatures` `input.format == 2`).
fn webp_is_lossless(data: &[u8]) -> bool {
    if data.len() < 16 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return false;
    }
    let mut off = 12usize;
    let mut chunks = 0usize;
    while off.checked_add(8).is_some_and(|end| end <= data.len()) && chunks < 64 {
        chunks += 1;
        let fourcc = &data[off..off + 4];
        let size = u32::from_le_bytes([data[off + 4], data[off + 5], data[off + 6], data[off + 7]])
            as usize;
        if fourcc == b"VP8L" {
            return true;
        }
        if fourcc == b"VP8 " {
            return false;
        }
        // Chunks are padded to even byte boundaries.
        let padded = size.saturating_add(size & 1);
        let Some(next) = off.checked_add(8).and_then(|v| v.checked_add(padded)) else {
            break;
        };
        off = next;
    }
    false
}

impl ZenDecoder {
    /// Get exact frame delay in milliseconds from the most recently decoded
    /// animation frame (preserves non-multiple-of-10 ms durations such as WebP
    /// 17 ms or 9 ms frames without centisecond truncation).
    pub fn last_frame_delay_ms(&self) -> Option<u32> {
        self.last_delay_ms
    }

    /// Get frame delay in centiseconds (GIF convention) from milliseconds.
    pub fn last_frame_delay(&self) -> Option<u16> {
        self.last_delay_ms.filter(|&ms| ms > 0).map(|ms| (ms / 10) as u16)
    }

    pub fn get_loop_count(&self) -> Option<u32> {
        self.loop_count
    }

    fn is_lossless(&self) -> bool {
        if let Some(info) = &self.cached_info
            && let Some(src) = info.source_encoding_details()
        {
            return src.is_lossless();
        }
        match self.format {
            #[cfg(feature = "zen-codecs")]
            ZenFormat::Png => true,
            #[cfg(feature = "bmp")]
            ZenFormat::Bmp => true,
            #[cfg(feature = "ico")]
            ZenFormat::Ico => true,
            #[cfg(feature = "tiff")]
            ZenFormat::Tiff => true,
            #[cfg(feature = "zen-codecs")]
            ZenFormat::WebP => webp_is_lossless(self.data_slice()),
            _ => false,
        }
    }
}

impl Decoder for ZenDecoder {
    fn initialize(&mut self, _c: &Context) -> Result<()> {
        Ok(())
    }

    fn get_unscaled_image_info(&mut self, c: &Context) -> Result<s::ImageInfo> {
        self.ensure_info_probed(c)?;
        let info = self.cached_info.as_ref().unwrap();
        Ok(s::ImageInfo {
            frame_decodes_into: if info.has_alpha {
                s::PixelFormat::Bgra32
            } else {
                s::PixelFormat::Bgr32
            },
            image_width: info.width as i32,
            image_height: info.height as i32,
            preferred_mime_type: self.format.mime_type().to_owned(),
            preferred_extension: self.format.extension().to_owned(),
            lossless: self.is_lossless(),
            multiple_frames: matches!(
                info.sequence,
                zc::ImageSequence::Animation { frame_count, .. } if frame_count != Some(1)
            ),
        })
    }

    fn get_scaled_image_info(&mut self, c: &Context) -> Result<s::ImageInfo> {
        self.get_unscaled_image_info(c)
    }

    fn get_exif_rotation_flag(&mut self, c: &Context) -> Result<Option<i32>> {
        if self.ignore_exif_orientation || !has_exif_orientation(self.format) {
            return Ok(None);
        }
        self.ensure_info_probed(c)?;
        let info = self.cached_info.as_ref().unwrap();
        if !info.orientation.is_identity() {
            return Ok(Some(info.orientation.to_exif() as i32));
        }
        // `Orientation::Identity` is also the default when no EXIF orientation
        // tag is present. For EXIF-driven formats (JPEG, WebP, PNG), inspect
        // the probed EXIF blob so an explicit `Orientation = 1` tag reports
        // `Some(1)` (and WebP/PNG EXIF orientation is honored even when not
        // mirrored onto `info.orientation`). For AVIF, container `irot`/`imir`
        // boxes (already reported on `info.orientation`) are authoritative per MIAF.
        if matches!(self.format, ZenFormat::Jpeg | ZenFormat::WebP | ZenFormat::Png)
            && let Some(exif) = info.embedded_metadata.exif.as_deref()
            && let Some(orient) = zc::helpers::parse_exif_orientation(exif)
        {
            return Ok(Some(orient.to_exif() as i32));
        }
        Ok(None)
    }

    fn tell_decoder(&mut self, _c: &Context, tell: s::DecoderCommand) -> Result<()> {
        match tell {
            s::DecoderCommand::DiscardColorProfile => {
                self.ignore_color_profile = true;
            }
            s::DecoderCommand::IgnoreColorProfileErrors => {
                self.ignore_color_profile_errors = true;
            }
            s::DecoderCommand::HonorGamaChrm(honor) => {
                self.honor_gama_chrm = honor;
            }
            s::DecoderCommand::HonorGamaOnly(honor) => {
                self.honor_gama_only = honor;
            }
            s::DecoderCommand::IgnoreExifOrientation => {
                self.ignore_exif_orientation = true;
            }
            s::DecoderCommand::SelectFrame(frame) => {
                let next = Some(frame.max(0) as u32);
                if self.target_frame != next {
                    self.target_frame = next;
                    #[cfg(feature = "tiff")]
                    if self.format == ZenFormat::Tiff {
                        self.cached_info = None;
                    }
                    #[cfg(feature = "ico")]
                    if self.format == ZenFormat::Ico {
                        self.cached_info = None;
                        if let Some(target) = next
                            && let Ok(idx) = u16::try_from(target)
                        {
                            self.config = Box::new(
                                zenbitmaps::IcoDecoderConfig::new()
                                    .with_selection(zenbitmaps::IcoEntrySelection::Index(idx)),
                            );
                        }
                    }
                }
            }
            s::DecoderCommand::RestoreJpeg(mode) => {
                self.jpeg_restoration = Some(mode);
            }
            _ => {}
        }
        Ok(())
    }

    fn read_frame(&mut self, c: &Context) -> Result<BitmapKey> {
        return_if_cancelled!(c);
        self.apply_jpeg_restoration(c)?;
        self.ensure_data_available(c)?;
        self.ensure_info_probed(c)?;

        // ── Zencodec path (all formats via push_decode) ──
        let info = self.cached_info.as_ref().unwrap().clone();
        let source_profile = self.source_profile_from_info(&info);
        let has_alpha = info.has_alpha;

        let err_kind = self.decode_error_kind();
        let mut effective_limits = decode_limits_from_security(c.current_security());
        // Pre-flight decode memory gate: codec working-set estimate + decoded buffer.
        if let Some(policy) = c.current_security().mem_budget_policy.as_ref() {
            let chars = zc::estimate::ImageCharacteristics::new(
                info.width,
                info.height,
                zenpixels::PixelFormat::RGBA8_SRGB,
            );
            let mut env = zc::estimate::ComputeEnvironment::host();
            if let Some(n) = c.current_security().max_threads {
                env = env.with_cores(n as usize);
            }
            let est = self.config.estimate_decode_resources(&chars, &env);
            if let Err((name, limit, actual)) =
                check_stage_memory(policy, &est, info.width, info.height)
            {
                return Err(nerror!(
                    err_kind.clone(),
                    "decode memory budget {} exceeded: estimated {} bytes >= limit {} bytes",
                    name,
                    actual,
                    limit
                ));
            }
            // Cap the codec's runtime working set to the budget ceiling minus the
            // exact decoded buffer (per-stage backstop beneath the estimate gate).
            if let Some(ceiling) = policy.byte_ceiling() {
                let buffer =
                    (info.width as u64).saturating_mul(info.height as u64).saturating_mul(4);
                let codec_cap = ceiling.saturating_sub(buffer).max(1);
                let limits = effective_limits.get_or_insert_with(zc::ResourceLimits::default);
                limits.max_memory_bytes =
                    Some(limits.max_memory_bytes.map_or(codec_cap, |m| m.min(codec_cap)));
            }
        }
        // Request RGBA8_SRGB — every zen codec's native 4bpp format — so the
        // codec writes directly into the imageflow RGBA bitmap with zero swizzle.
        // For HDR PQ/HLG inputs, pass an empty preference slice so the codec
        // delivers its native high-bit-depth (10/12/16-bit or f32) buffer for
        // BT.2446A tone mapping without early 8-bit quantization.
        let hdr_tone_map = source_profile.is_hdr();
        let preferred_sdr = [zenpixels::PixelFormat::RGBA8_SRGB];
        let preferred: &[zenpixels::PixelFormat] = if hdr_tone_map { &[] } else { &preferred_sdr };

        // Animation path: use persistent full-frame decoder
        let is_animated = matches!(info.sequence, zc::ImageSequence::Animation { .. });
        if let Some(t) = self.target_frame {
            match info.sequence {
                zc::ImageSequence::Animation { frame_count: Some(fc), .. }
                | zc::ImageSequence::Multi { image_count: Some(fc), .. }
                    if t >= fc =>
                {
                    return Err(nerror!(
                        ErrorKind::InvalidArgument,
                        "Requested frame {} out of range (image has {} frames)",
                        t,
                        fc
                    ));
                }
                zc::ImageSequence::Single if !always_use_frame_decoder(self.format) && t > 0 => {
                    return Err(nerror!(
                        ErrorKind::InvalidArgument,
                        "Requested frame {} out of range (image has 1 frame)",
                        t
                    ));
                }
                _ => {}
            }
        }

        // Multi-page TIFF selection path: use zentiff::collection::TiffCollectionFactory
        // when SelectFrame was requested so any IFD page can be decoded cleanly.
        #[cfg(feature = "tiff")]
        if self.format == ZenFormat::Tiff
            && let Some(target) = self.target_frame
        {
            let w = info.width;
            let h = info.height;
            let frame_px = u64::from(w).saturating_mul(u64::from(h));
            if let Some(limit) = c.current_security().max_total_file_pixels
                && frame_px > limit
            {
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "Frame pixel count ({}) exceeds max_total_file_pixels ({})",
                    frame_px,
                    limit
                ));
            }
            let data = self.data_slice();
            let (bitmap, page_profile) =
                decode_tiff_page(data, target, c, effective_limits, self.ignore_color_profile)?;
            let mut bitmaps = c.borrow_bitmaps_mut().map_err(|e| e.track())?;
            let bitmap_key = bitmaps.insert_bitmap(bitmap);
            if !matches!(page_profile, SourceProfile::Srgb) {
                let mut bm = bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.track())?;
                let result = cms::transform_to_srgb(&mut bm, &page_profile);
                if let Err(e) = result
                    && !self.ignore_color_profile_errors
                {
                    return Err(e);
                }
            }
            self.has_more = Some(false);
            return Ok(bitmap_key);
        }
        if always_use_frame_decoder(self.format) || is_animated || self.frame_dec.is_some() {
            self.refresh_thread_pool(c.current_security().max_threads);
            if self.frame_dec.is_none() {
                // Upfront O(1) check when header declares frame_count and the
                // caller is decoding the whole animation (not a single SelectFrame).
                if self.target_frame.is_none()
                    && let zc::ImageSequence::Animation { frame_count: Some(fc), .. } =
                        info.sequence
                {
                    let declared_total = u64::from(fc)
                        .saturating_mul(u64::from(info.width))
                        .saturating_mul(u64::from(info.height));
                    self.check_total_file_pixels(c, declared_total)?;
                }

                // Animation decoder needs ownership; use Cow::Owned.
                // For memory-backed IoProxy this copies; for file-backed it takes the buffer.
                let data = self.take_data_owned();
                let target = self.target_frame;
                if let Some(t) = target {
                    self.frame_index = t;
                }
                let mut job = self.make_job(c, effective_limits);
                // Use set_start_frame_index to let the codec skip internally
                if let Some(t) = target {
                    job.set_start_frame_index(t);
                }
                let frame_dec =
                    job.into_animation_frame_decoder(Cow::Owned(data), preferred).map_err(|e| {
                        map_codec_error(
                            err_kind.clone(),
                            &format!("{} frame decoder", self.format.extension()),
                            &*e,
                        )
                    })?;
                self.loop_count = frame_dec.loop_count();
                self.frame_dec = Some(frame_dec);
            }

            // Get next frame from peeked buffer or from decoder
            let frame = if let Some(f) = self.peeked_frame.take() {
                Some(f)
            } else {
                // Reject before rendering when the next canvas frame alone would
                // already exceed max_total_file_pixels.
                let expected_px = u64::from(info.width).saturating_mul(u64::from(info.height));
                self.check_total_file_pixels(c, expected_px)?;
                // Thread the per-call pulse: the animation frame decoders for
                // GIF/WebP/AVIF honor this argument for per-frame cancellation.
                let frame_dec = self.frame_dec.as_mut().unwrap();
                let stop = c.cancellation_token();
                install_pooled(&self.thread_pool, move || {
                    let pulse = StopOnly::borrowed(&stop);
                    frame_dec.render_next_frame_owned(Some(&pulse))
                })
                .map_err(|e| map_codec_error(err_kind.clone(), "frame decode", &*e))?
            };

            let frame = frame.ok_or_else(|| {
                if let Some(t) = self.target_frame {
                    nerror!(
                        ErrorKind::InvalidArgument,
                        "Requested frame {} out of range (no frame at index {})",
                        t,
                        t
                    )
                } else {
                    nerror!(ErrorKind::InvalidOperation, "No more frames available")
                }
            })?;

            let (w, h) = {
                let ps = frame.pixels();
                (ps.width(), ps.height())
            };
            let frame_px = u64::from(w).saturating_mul(u64::from(h));
            self.decoded_pixels_total = self.check_total_file_pixels(c, frame_px)?;

            self.last_delay_ms = Some(frame.duration().ticks_at(1000).unwrap_or(0) as u32);
            self.frame_index += 1;

            let frame_buf = frame.into_buffer();
            let (bitmap, cms_applied) = if hdr_tone_map {
                let stop = c.cancellation_token();
                let pulse = StopOnly::borrowed(&stop);
                match cms::tone_map_hdr_buf_to_bitmap(
                    frame_buf.clone(),
                    &source_profile,
                    info.has_alpha,
                    Some(&pulse),
                ) {
                    Ok(bmp) => (bmp, true),
                    Err(e) if self.ignore_color_profile_errors => (
                        Bitmap::from_decoded_pixel_buf(frame_buf, info.has_alpha)
                            .map_err(|e| e.track())?,
                        true,
                    ),
                    Err(e) => return Err(e),
                }
            } else {
                (
                    Bitmap::from_decoded_pixel_buf(frame_buf, info.has_alpha)
                        .map_err(|e| e.track())?,
                    false,
                )
            };
            let mut bitmaps = c.borrow_bitmaps_mut().map_err(|e| e.track())?;
            let bitmap_key = bitmaps.insert_bitmap(bitmap);

            // Apply CMS transform if needed — mirror the single-frame path below.
            // Animated WebP/AVIF/JXL can carry a non-sRGB ICC profile or CICP;
            // without this every frame would be encoded in its source color space
            // while tagged StandardRGB. (GIF reaches here too but carries no
            // profile, so source_profile is Srgb and this is a no-op.)
            if !cms_applied && !matches!(source_profile, SourceProfile::Srgb) {
                let mut bitmap = bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.track())?;
                let result = cms::transform_to_srgb(&mut bitmap, &source_profile);
                if let Err(e) = result
                    && !self.ignore_color_profile_errors
                {
                    return Err(e);
                }
            }

            // Determine if more frames remain
            if self.target_frame.is_some() {
                self.has_more = Some(false);
            } else {
                let frame_dec = self.frame_dec.as_mut().unwrap();
                let stop = c.cancellation_token();
                match install_pooled(&self.thread_pool, move || {
                    let pulse = StopOnly::borrowed(&stop);
                    frame_dec.render_next_frame_owned(Some(&pulse))
                }) {
                    Ok(Some(next)) => {
                        // Enforce cumulative max_total_file_pixels immediately when
                        // a subsequent frame exists, stopping animation bombs before
                        // allocating another bitmap or decoding further frames while
                        // preserving exact-boundary animations where lookahead is None.
                        let next_px = u64::from(next.pixels().width())
                            .saturating_mul(u64::from(next.pixels().height()));
                        self.check_total_file_pixels(c, next_px)?;
                        self.peeked_frame = Some(next);
                        self.has_more = Some(true);
                    }
                    Ok(None) => {
                        self.has_more = Some(false);
                    }
                    Err(e) => {
                        return Err(map_codec_error(
                            err_kind,
                            &format!(
                                "{} frame {} lookahead",
                                self.format.extension(),
                                self.frame_index
                            ),
                            &*e,
                        ));
                    }
                }
            }

            return Ok(bitmap_key);
        }

        // ── Single-frame path ──
        // Try push_decode with BitmapRowSink. If begin() rejects the format
        // (non-U8), fall back to into_decoder which does format negotiation.
        // Check `frame_px` per-decode without accumulating across jobs on a
        // cached still decoder (animation accumulation stays in the branch above).
        let w = info.width;
        let h = info.height;
        let frame_px = u64::from(w).saturating_mul(u64::from(h));
        if let Some(limit) = c.current_security().max_total_file_pixels
            && frame_px > limit
        {
            return Err(nerror!(
                ErrorKind::SizeLimitExceeded,
                "Frame pixel count ({}) exceeds max_total_file_pixels ({})",
                frame_px,
                limit
            ));
        }
        let data = self.data_slice();
        let decode_policy = self.decode_policy_for(&info);

        // For formats that have a faster buffered decode (currently JPEG, with
        // rayon-parallel output above ~2 MPx), or HDR PQ/HLG inputs that need
        // native high-bit-depth tone mapping before 8-bit conversion, skip
        // 8-bit push_decode and decode directly into a PixelBuf.
        let (bitmaps, bitmap_key, cms_applied) = if hdr_tone_map
            || prefers_buffered_decode(self.format)
        {
            let output =
                self.decode_buffered(c, data, effective_limits, decode_policy, preferred, None)?;

            let buf = output.into_buffer();
            if buf.width() != w || buf.height() != h {
                return Err(nerror!(
                    ErrorKind::ImageDecodingError,
                    "{} decoded {}x{} but info reported {}x{}",
                    self.format.extension(),
                    buf.width(),
                    buf.height(),
                    w,
                    h
                ));
            }
            let (bitmap, applied) = if hdr_tone_map {
                let stop = c.cancellation_token();
                let pulse = StopOnly::borrowed(&stop);
                match cms::tone_map_hdr_buf_to_bitmap(
                    buf.clone(),
                    &source_profile,
                    has_alpha,
                    Some(&pulse),
                ) {
                    Ok(bmp) => (bmp, true),
                    Err(e) if self.ignore_color_profile_errors => (
                        Bitmap::from_decoded_pixel_buf(buf, has_alpha).map_err(|e| e.track())?,
                        true,
                    ),
                    Err(e) => return Err(e),
                }
            } else {
                (Bitmap::from_decoded_pixel_buf(buf, has_alpha).map_err(|e| e.track())?, false)
            };
            let mut bitmaps = c.borrow_bitmaps_mut().map_err(|e| e.track())?;
            let key = bitmaps.insert_bitmap(bitmap);
            (bitmaps, key, applied)
        } else {
            // For PNG, pass an empty preference slice so zenpng streams its native
            // 8-bit layout (RGBA8/RGB8/Gray8/GrayA8) directly into BitmapRowSink
            // instead of negotiating RGB8 -> RGBA8 (which falls back to
            // copy_decode_to_sink). Non-U8 PNGs (e.g. 16-bit) are rejected in
            // BitmapRowSink::begin() and fall back to decode_buffered.
            let push_preferred: &[zenpixels::PixelFormat] = match self.format {
                zc::ImageFormat::Png => &[],
                _ => preferred,
            };
            let mut bitmaps = c.borrow_bitmaps_mut().map_err(|e| e.track())?;
            let bitmap_key = bitmaps
                .create_bitmap_u8(
                    w,
                    h,
                    PixelLayout::RGBA,
                    has_alpha,
                    BitmapCompositing::ReplaceSelf,
                )
                .map_err(|e| e.track())?;

            let push_err = {
                let mut bitmap = bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.track())?;
                let (dst, dst_stride) = bitmap.as_strided_mut();

                let mut sink = BitmapRowSink::new(dst, dst_stride);
                let config = &self.config;
                let limits = effective_limits;
                let pulse = SharedPulse::new(StopOnly::new(c.cancellation_token()));
                let preferred_ref = push_preferred;
                match run_pooled(c.current_security().max_threads, move || {
                    let mut job = config.dyn_job();
                    if let Some(l) = limits {
                        job.set_limits(l);
                    }
                    job.set_pulse(pulse);
                    if let Some(p) = decode_policy {
                        let _ = job.try_set_policy(p);
                    }
                    job.push_decode(Cow::Borrowed(data), &mut sink, preferred_ref)
                }) {
                    Ok(_) => None,
                    Err(e) if codec_error_is_stopped(&*e) => {
                        drop(bitmap);
                        bitmaps.free(bitmap_key);
                        return Err(map_codec_error(
                            ErrorKind::ImageDecodingError,
                            &format!("{} push decode", self.format.extension()),
                            &*e,
                        ));
                    }
                    Err(e) => Some(map_codec_error(
                        ErrorKind::ImageDecodingError,
                        &format!("{} push decode", self.format.extension()),
                        &*e,
                    )),
                }
            };

            if let Some(pe) = push_err {
                // Free the unused pre-allocated bitmap before fallback decode so
                // peak memory does not hold two full-frame buffers simultaneously.
                bitmaps.free(bitmap_key);
                drop(bitmaps);

                let output = self.decode_buffered(
                    c,
                    data,
                    effective_limits,
                    decode_policy,
                    preferred,
                    Some(pe),
                )?;

                let buf = output.into_buffer();
                if buf.width() != w || buf.height() != h {
                    return Err(nerror!(
                        ErrorKind::ImageDecodingError,
                        "{} decoded {}x{} but info reported {}x{}",
                        self.format.extension(),
                        buf.width(),
                        buf.height(),
                        w,
                        h
                    ));
                }
                let bitmap =
                    Bitmap::from_decoded_pixel_buf(buf, has_alpha).map_err(|e| e.track())?;
                let mut bitmaps = c.borrow_bitmaps_mut().map_err(|e| e.track())?;
                let key = bitmaps.insert_bitmap(bitmap);
                (bitmaps, key, false)
            } else {
                (bitmaps, bitmap_key, false)
            }
        };

        // Apply CMS transform if needed
        if !cms_applied && !matches!(source_profile, SourceProfile::Srgb) {
            let mut bitmap = bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.track())?;
            let result = cms::transform_to_srgb(&mut bitmap, &source_profile);
            if let Err(e) = result
                && !self.ignore_color_profile_errors
            {
                return Err(e);
            }
        }

        self.has_more = Some(false);
        Ok(bitmap_key)
    }

    fn has_more_frames(&mut self) -> Result<bool> {
        Ok(self.has_more.unwrap_or(true))
    }

    fn as_any(&self) -> &dyn Any {
        self as &dyn Any
    }
}

#[cfg(feature = "tiff")]
fn map_tiff_collection_err(context: &str, err: &(dyn std::error::Error + 'static)) -> FlowError {
    if let Some(te) = zc::find_cause::<zentiff::TiffError>(err) {
        match te {
            zentiff::TiffError::Stopped(enough::StopReason::TimedOut) => {
                return FlowError::from_dyn_codec_error(ErrorKind::OperationTimedOut, context, err);
            }
            zentiff::TiffError::Stopped(_) => {
                return FlowError::from_dyn_codec_error(
                    ErrorKind::OperationCancelled,
                    context,
                    err,
                );
            }
            zentiff::TiffError::LimitExceeded(_) => {
                return FlowError::from_dyn_codec_error(ErrorKind::SizeLimitExceeded, context, err);
            }
            _ => {}
        }
    }
    if zc::find_cause::<zc::LimitExceeded>(err).is_some() {
        return FlowError::from_dyn_codec_error(ErrorKind::SizeLimitExceeded, context, err);
    }
    map_codec_error(ErrorKind::ImageDecodingError, context, err)
}

#[cfg(feature = "tiff")]
fn probe_tiff_page_info(data: &[u8], target: u32, c: &Context) -> Result<ZenImageInfo> {
    use zc::collection::{
        Collection as _, CollectionFactory as _, CollectionOpenContext, Composition,
    };
    use zc::source::{ReadAtShim, SliceReadAt};

    let mut source = ReadAtShim(SliceReadAt::new(data));
    let mut open_ctx = CollectionOpenContext::new(
        ZenFormat::Tiff,
        Composition::Composited,
        SharedPulse::new(StopOnly::new(c.cancellation_token())),
    );
    open_ctx.limits = decode_limits_from_security(c.current_security());

    let mut collection = zentiff::collection::TiffCollectionFactory::new()
        .open_with(&mut source, open_ctx)
        .map_err(|e| map_tiff_collection_err("tiff collection open", e.as_ref()))?;

    let mut cursor =
        collection.images().map_err(|e| map_tiff_collection_err("tiff collection images", &e))?;
    let mut pages = Vec::new();
    while let Some(id) = collection
        .next(&mut cursor)
        .map_err(|e| map_tiff_collection_err("tiff collection next", &e))?
    {
        pages.push(id);
    }

    let Some(page_id) = pages.get(target as usize) else {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "Requested frame {} out of range (image has {} frames)",
            target,
            pages.len()
        ));
    };

    let desc = collection
        .describe(page_id)
        .map_err(|e| map_tiff_collection_err("tiff page describe", &e))?;
    let (w, h) = desc.stored_size;
    let orientation = desc.stored_orientation.unwrap_or_default();

    let mut info = ZenImageInfo::new(w, h, ZenFormat::Tiff)
        .with_orientation(orientation)
        .with_source_encoding_details(zentiff::codec::TiffSourceEncoding);
    if pages.len() > 1 {
        info = info.with_sequence(zc::ImageSequence::Multi {
            image_count: Some(pages.len() as u32),
            random_access: true,
        });
    }
    if target == 0 {
        let tiff_cfg = zentiff::codec::TiffDecoderCodecConfig::new();
        let mut job = tiff_cfg.dyn_job();
        if let Some(limits) = decode_limits_from_security(c.current_security()) {
            job.set_limits(limits);
        }
        job.set_pulse(SharedPulse::new(StopOnly::new(c.cancellation_token())));
        if let Ok(p0) = job.probe(data)
            && p0.width == w
            && p0.height == h
        {
            info = info.with_alpha(p0.has_alpha);
        }
    }
    Ok(info)
}

#[cfg(feature = "tiff")]
fn decode_tiff_page(
    data: &[u8],
    target: u32,
    c: &Context,
    limits: Option<zc::ResourceLimits>,
    ignore_color_profile: bool,
) -> Result<(Bitmap, SourceProfile)> {
    use zc::collection::{
        Collection as _, CollectionFactory as _, CollectionOpenContext, Composition, ImageRequest,
    };
    use zc::source::{ReadAtShim, SliceReadAt};

    let mut source = ReadAtShim(SliceReadAt::new(data));
    let mut open_ctx = CollectionOpenContext::new(
        ZenFormat::Tiff,
        Composition::Composited,
        SharedPulse::new(StopOnly::new(c.cancellation_token())),
    );
    open_ctx.limits = limits;

    let mut collection = zentiff::collection::TiffCollectionFactory::new()
        .open_with(&mut source, open_ctx)
        .map_err(|e| map_tiff_collection_err("tiff collection open", e.as_ref()))?;

    let mut cursor =
        collection.images().map_err(|e| map_tiff_collection_err("tiff collection images", &e))?;
    let mut pages = Vec::new();
    while let Some(id) = collection
        .next(&mut cursor)
        .map_err(|e| map_tiff_collection_err("tiff collection next", &e))?
    {
        pages.push(id);
    }

    let Some(page_id) = pages.get(target as usize) else {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "Requested frame {} out of range (image has {} frames)",
            target,
            pages.len()
        ));
    };

    let output = collection
        .decode(page_id, &ImageRequest::new())
        .map_err(|e| map_tiff_collection_err("tiff page decode", &e))?;

    let tiff_info = output.interpretation().source_details.get::<zentiff::TiffInfo>();
    let (has_alpha, profile) = if let Some(tiff) = tiff_info {
        let has_alpha = matches!(tiff.extra_samples(), [1 | 2])
            || matches!(
                tiff.color_type,
                zentiff::TiffColorType::RGBA(_) | zentiff::TiffColorType::CMYKA(_)
            );
        let profile = if ignore_color_profile {
            SourceProfile::Srgb
        } else if let Some(ref icc) = tiff.icc_profile {
            let is_gray = match zenpixels::IccColorSpace::from_icc(icc) {
                Some(zenpixels::IccColorSpace::Gray) => true,
                Some(_) => false,
                None => tiff.channels == 1,
            };
            if is_gray {
                if tiff.channels >= 3 {
                    SourceProfile::Srgb
                } else {
                    SourceProfile::IccProfileGray(icc.clone())
                }
            } else {
                SourceProfile::IccProfile(icc.clone())
            }
        } else {
            SourceProfile::Srgb
        };
        (has_alpha, profile)
    } else {
        (false, SourceProfile::Srgb)
    };

    let bitmap = output
        .with_pixels(|view| Bitmap::from_decoded_pixel_view(&view, has_alpha))
        .map_err(|e| map_tiff_collection_err("tiff page map", &e))??;

    Ok((bitmap, profile))
}

#[cfg(test)]
mod decode_limit_tests {
    use super::*;

    #[test]
    fn decode_limits_from_security_does_not_clamp_working_set_to_4_bpp() {
        let sec = imageflow_types::ExecutionSecurity::sane_defaults();
        let limits = decode_limits_from_security(&sec).expect("default security yields limits");
        assert_eq!(limits.max_width, Some(12_000));
        assert_eq!(limits.max_height, Some(12_000));
        assert_eq!(limits.max_pixels, Some(100_000_000));
        assert_eq!(
            limits.max_memory_bytes, None,
            "dimension limits must not clamp codec working-set max_memory_bytes to 4 B/px"
        );
    }
}
