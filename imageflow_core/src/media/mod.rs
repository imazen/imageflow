//! Modern canonical Zen pipeline, video media (`AV1`/`VP8`/`VP9` × `MP4`/`WebM`/`IVF`),
//! sans-I/O streaming session, and opt-in Tokio async driver for `imageflow_core`.
//!
//! 100% safe Rust (`forbid(unsafe_code)` when `c-codecs` is disabled). All C ABI
//! translation lives exclusively in `imageflow_abi::streaming`.

#[cfg(feature = "streaming-async")]
pub mod async_driver;
pub mod bindings;
pub mod probe;
#[cfg(feature = "streaming")]
pub mod progress;
pub mod report;
#[cfg(feature = "streaming")]
pub mod session;
#[cfg(feature = "streaming-async")]
pub mod worker;

#[cfg(feature = "streaming-async")]
pub use async_driver::{
    AsyncJobHandle, AsyncJobHooks, AsyncProgressMode, AsyncStartError, NotificationActivator,
    NOTIFY_EVENT, NOTIFY_PROGRESS, NOTIFY_STOP,
};
pub use bindings::{
    BindingAccess, BindingSpec, FileReadAtSource, IoEvent, IoInput, IoTicket, JobStop,
    OperationKind, ReadAtSource, Reply, SliceReadAtSource, StopCause, Visibility, WorkQuota,
};
#[cfg(feature = "streaming")]
pub use progress::{ProgressMode, ProgressObserver, ProgressStatus, ProgressSummary};
pub use report::{
    build_capabilities_report, CapabilitiesReportV2, ClockV2, CompareMetricResultV2,
    CompareReportV2, DimensionsV2, EstimateReportV2, InspectReportV2, InspectTrackV2,
    IqaMetricCapabilityV2, MediaRouteCapabilityV2, MetricIdDto, PublicationReceiptV2,
    StartupDependenciesV2, StreamErrorReportV2,
};
#[cfg(feature = "streaming")]
pub use session::{CopyPendingError, MediaSession, SessionError};

use std::num::NonZeroU32;
use std::sync::{Arc, OnceLock};

use serde::Deserialize;

use crate::context::ModernContextConfig;
use crate::{Context, ErrorKind, FlowError, Result};

use zc::{CodecSet, ResourceLimits};
use zencodecs::bundles;
use zencodecs::engine::{Engine, WorkspacePolicy};
use zenpipe::canonical::HostServices;

/// Resolve a `timeout_ms` ceiling into an absolute monotonic [`std::time::Instant`], returning
/// `None` if it exceeds [`crate::modern_endpoints::MAX_TIMEOUT_MS`] or overflows the host
/// monotonic clock.
pub(crate) fn deadline_instant_from_timeout_ms(ms: u64) -> Option<std::time::Instant> {
    crate::modern_endpoints::deadline_instant_from_timeout_ms(ms)
}

/// Validate BOTH `base_timeout_ms` and `req_lim.timeout_ms` BEFORE intersecting `min(base, req)`
/// so a valid shorter timeout can never mask an invalid/overflow timeout, then intersect all
/// resource limits into `services`.
pub(crate) fn validate_and_apply_modern_limits(
    services: &mut HostServices,
    req_lim: Option<&ModernLimitsV2>,
    base_timeout_ms: Option<u64>,
) -> Result<Option<u64>> {
    if let Some(ms) = base_timeout_ms
        && deadline_instant_from_timeout_ms(ms).is_none()
    {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "context limits.timeout_ms {} cannot be represented as a monotonic deadline",
            ms
        ));
    }
    if let Some(ms) = req_lim.and_then(|l| l.timeout_ms)
        && deadline_instant_from_timeout_ms(ms).is_none()
    {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "limits.timeout_ms {} cannot be represented as a monotonic deadline",
            ms
        ));
    }
    Ok(apply_modern_limits(services, req_lim, base_timeout_ms))
}

/// Shared strict per-request resource limit overrides accepted identically across
/// `v2/configure_context`, `v1/execute_zen`, `v2/execute`, `v2/inspect`, `v2/estimate`,
/// and `MediaSession::create*` envelopes.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModernLimitsV2 {
    #[serde(default)]
    pub max_memory_bytes: Option<u64>,
    #[serde(default)]
    pub max_output_bytes: Option<u64>,
    #[serde(default)]
    pub max_input_bytes: Option<u64>,
    #[serde(default)]
    pub max_frames: Option<u32>,
    #[serde(default)]
    pub max_dimension: Option<u32>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

/// Intersect per-request [`ModernLimitsV2`] into `services` (may only tighten ceilings).
/// Returns the tightest resolved wall-clock deadline in milliseconds, if any.
pub fn apply_modern_limits(
    services: &mut HostServices,
    req_lim: Option<&ModernLimitsV2>,
    base_timeout_ms: Option<u64>,
) -> Option<u64> {
    let mut deadline_ms = base_timeout_ms;
    let Some(rl) = req_lim else {
        return deadline_ms;
    };
    let mut lim = services.limits.unwrap_or_default();
    if let Some(m) = rl.max_memory_bytes {
        lim = lim.with_max_memory(lim.max_memory_bytes.map_or(m, |c| c.min(m)));
    }
    if let Some(o) = rl.max_output_bytes {
        lim = lim.with_max_output(lim.max_output_bytes.map_or(o, |c| c.min(o)));
    }
    if let Some(i) = rl.max_input_bytes {
        lim = lim.with_max_input_bytes(lim.max_input_bytes.map_or(i, |c| c.min(i)));
    }
    if let Some(f) = rl.max_frames {
        lim = lim.with_max_frames(lim.max_frames.map_or(f, |c| c.min(f)));
    }
    if let Some(d) = rl.max_dimension {
        lim = lim.with_max_width(lim.max_width.map_or(d, |c| c.min(d)));
        lim = lim.with_max_height(lim.max_height.map_or(d, |c| c.min(d)));
    }
    if let Some(t) = rl.timeout_ms {
        deadline_ms = Some(deadline_ms.map_or(t, |c| c.min(t)));
    }
    services.limits = Some(lim);
    deadline_ms
}

/// Lazily initialized process-shared immutable [`zencodecs::Engine`] carrying all
/// compiled-in still, animation, video codec, container, `moxcms`, and score-only IQA registrations.
pub fn shared_modern_engine() -> Result<Arc<Engine>> {
    static ENGINE: OnceLock<std::result::Result<Arc<Engine>, String>> = OnceLock::new();
    let cached = ENGINE.get_or_init(|| {
        let set = bundles::register_all_enabled(CodecSet::new())
            .map_err(|e| format!("failed to register zencodecs codecs: {e}"))?;
        let engine = Engine::new(set)
            .map_err(|e| format!("failed to initialize zencodecs Engine: {e}"))?
            .with_color_services(bundles::moxcms_color_services());
        #[cfg(any(
            feature = "iqa-zensim",
            feature = "iqa-ssimulacra2",
            feature = "iqa-butteraugli"
        ))]
        let engine =
            zencodecs::iqa::register_enabled_scorers(engine, NonZeroU32::new(8).expect("non-zero"))
                .map_err(|e| format!("failed to register zencodecs IQA scorers: {e}"))?;
        Ok(Arc::new(engine))
    });
    match cached {
        Ok(eng) => Ok(Arc::clone(eng)),
        Err(msg) => Err(nerror!(ErrorKind::InternalError, "{}", msg)),
    }
}

/// Snapshot immutable [`HostServices`] (policy + ceiling limits) from an Imageflow [`Context`].
///
/// Intersects legacy `ExecutionSecurity` with explicit `ModernContextConfig` limits so
/// modern execution can never exceed host-configured safety ceilings.
pub fn host_services_from_context(ctx: &Context) -> HostServices {
    host_services_from_parts(&ctx.security, &ctx.modern_config())
}

/// Build [`HostServices`] from explicit security and modern config snapshots (zero borrow of `Context`).
pub fn host_services_from_parts(
    security: &imageflow_types::ExecutionSecurity,
    cfg: &ModernContextConfig,
) -> HostServices {
    let mut lim = ResourceLimits::default();

    // Intersect dimension ceilings.
    let mut max_w: Option<u32> = cfg.max_dimension;
    let mut max_h: Option<u32> = cfg.max_dimension;
    let mut max_px: Option<u64> = security.max_total_file_pixels;
    for frame_lim in [
        security.max_decode_size.as_ref(),
        security.max_frame_size.as_ref(),
        security.max_encode_size.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        max_w = min_opt_u32(max_w, Some(frame_lim.w));
        max_h = min_opt_u32(max_h, Some(frame_lim.h));
        let mp = frame_lim.megapixels;
        if mp.is_finite() && mp > 0.0 {
            let px = (mp as f64 * 1_000_000.0).min(u64::MAX as f64) as u64;
            max_px = min_opt_u64(max_px, Some(px));
        }
    }
    if let Some(w) = max_w {
        lim = lim.with_max_width(w);
    }
    if let Some(h) = max_h {
        lim = lim.with_max_height(h);
    }
    if let Some(px) = max_px {
        lim = lim.with_max_pixels(px);
    }
    let max_in = min_opt_u64(security.max_input_file_bytes.map(|v| v as u64), cfg.max_input_bytes);
    if let Some(b) = max_in {
        lim = lim.with_max_input_bytes(b);
    }
    if let Some(mem) = cfg.max_memory_bytes {
        lim = lim.with_max_memory(mem);
    }
    if let Some(out) = cfg.max_output_bytes {
        lim = lim.with_max_output(out);
    }
    if let Some(frames) = cfg.max_frames {
        lim = lim.with_max_frames(frames);
    }

    let policy = if cfg.workspace_policy_best_effort {
        WorkspacePolicy::BestEffort
    } else {
        WorkspacePolicy::Strict
    };

    let mut services = HostServices::new()
        .with_workspace_policy(policy)
        .with_limits(lim)
        .with_color_services(bundles::moxcms_color_services());

    if let Some(cap) = cfg.trace_capacity.and_then(NonZeroU32::new) {
        services.trace_capacity = Some(cap);
    }
    services
}

/// Format a `whereat::At<E>` error preserving the readable headline, every nested
/// [`std::error::Error::source`] cause, and the full `whereat` location trace (`{err:?}`).
fn format_whereat_diagnostic<E: std::error::Error>(err: &whereat::At<E>) -> String {
    use std::fmt::Write;
    let mut msg = format!("{err}");
    let mut source = err.error().source();
    while let Some(s) = source {
        let _ = write!(msg, "\n  caused by: {s}");
        source = s.source();
    }
    let debug = format!("{err:?}");
    if !debug.is_empty() && debug != msg {
        let _ = write!(msg, "\nwhereat trace:\n{debug}");
    }
    msg
}

/// Construct a [`FlowError`] recording the `#[track_caller]` call site in its location stack.
#[track_caller]
fn traced_flow_error(kind: ErrorKind, msg: String) -> FlowError {
    let loc = std::panic::Location::caller();
    FlowError::without_location(kind, msg).at(crate::errors::CodeLocation::new(
        loc.file(),
        loc.line(),
        loc.column(),
    ))
}

/// Map a `zenpipe::PipeError` into an Imageflow [`FlowError`] with accurate [`ErrorCategory`],
/// preserving the full `whereat` location trace and nested source chain.
#[track_caller]
pub(crate) fn map_pipe_error(err: whereat::At<zenpipe::PipeError>) -> FlowError {
    let msg = format_whereat_diagnostic(&err);
    match err.error() {
        zenpipe::PipeError::LimitExceeded(_) => {
            traced_flow_error(ErrorKind::SizeLimitExceeded, msg)
        }
        zenpipe::PipeError::Stopped(_) => traced_flow_error(ErrorKind::OperationCancelled, msg),
        zenpipe::PipeError::FormatMismatch { .. } => {
            traced_flow_error(ErrorKind::Category(crate::ErrorCategory::ActionNotSupported), msg)
        }
        zenpipe::PipeError::DimensionMismatch(_) => {
            traced_flow_error(ErrorKind::InvalidArgument, msg)
        }
        zenpipe::PipeError::Codec(boxed) => {
            if let Some(eng) = boxed.downcast_ref::<zencodecs::engine::EngineError>() {
                map_engine_error_ref(eng, &msg)
            } else if let Some(at_eng) =
                boxed.downcast_ref::<whereat::At<zencodecs::engine::EngineError>>()
            {
                map_engine_error_ref(at_eng.error(), &msg)
            } else {
                traced_flow_error(ErrorKind::InternalError, msg)
            }
        }
        zenpipe::PipeError::Op(s) => {
            if s.contains("cancelled") || s.contains("Cancelled") {
                traced_flow_error(ErrorKind::OperationCancelled, msg)
            } else if s.contains("not found") || s.contains("missing") || s.contains("unknown") {
                traced_flow_error(ErrorKind::InvalidArgument, msg)
            } else if s.contains("unsupported") || s.contains("Unsupported") || s.contains("policy")
            {
                traced_flow_error(
                    ErrorKind::Category(crate::ErrorCategory::ActionNotSupported),
                    msg,
                )
            } else if s.contains("limit") || s.contains("exceeds") || s.contains("budget") {
                traced_flow_error(ErrorKind::SizeLimitExceeded, msg)
            } else {
                traced_flow_error(ErrorKind::InvalidOperation, msg)
            }
        }
        _ => traced_flow_error(ErrorKind::InternalError, msg),
    }
}

/// Map a `zencodecs::engine::EngineError` into an Imageflow [`FlowError`], preserving its
/// `whereat` location trace and nested source chain.
#[track_caller]
pub(crate) fn map_engine_error(err: whereat::At<zencodecs::engine::EngineError>) -> FlowError {
    let msg = format_whereat_diagnostic(&err);
    map_engine_error_ref(err.error(), &msg)
}

#[track_caller]
pub(crate) fn map_engine_error_ref(err: &zencodecs::engine::EngineError, msg: &str) -> FlowError {
    use zencodecs::engine::Failure;
    let kind = match err.failure() {
        Failure::Stopped(_) => ErrorKind::OperationCancelled,
        Failure::ResourceLimit => ErrorKind::SizeLimitExceeded,
        Failure::InvalidRequest => ErrorKind::InvalidArgument,
        Failure::InvalidData | Failure::UnrecognizedFormat => ErrorKind::ImageDecodingError,
        Failure::Io => ErrorKind::DecodingIoError,
        Failure::TargetUnmet
        | Failure::PolicyRefusal
        | Failure::UnsupportedEffect
        | Failure::NoBackend(_)
        | Failure::NoMediaBackend
        | Failure::DeniedFormat(_)
        | Failure::MissingCms
        | Failure::UnknownInterpretation => {
            ErrorKind::Category(crate::ErrorCategory::ActionNotSupported)
        }
        Failure::BackendFailure | Failure::CorruptOutput => ErrorKind::InternalError,
        _ => ErrorKind::InternalError,
    };
    traced_flow_error(kind, msg.to_string())
}

fn min_opt_u32(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn min_opt_u64(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

#[cfg(test)]
mod whereat_bridge_tests {
    use super::*;

    #[test]
    fn map_pipe_error_preserves_whereat_trace_and_caller_location() {
        let pipe_err =
            whereat::At::wrap(zenpipe::PipeError::LimitExceeded("max memory exceeded".into()))
                .at()
                .at();
        let flow_err = map_pipe_error(pipe_err);
        assert_eq!(flow_err.kind, ErrorKind::SizeLimitExceeded);
        assert!(
            flow_err.message.contains("max memory exceeded"),
            "headline lost: {}",
            flow_err.message
        );
        assert!(
            flow_err.message.contains("whereat trace:") && flow_err.message.contains("mod.rs"),
            "whereat trace lost: {}",
            flow_err.message
        );
        assert!(!flow_err.at.is_empty(), "caller CodeLocation should be recorded");
    }

    #[test]
    fn map_engine_error_preserves_whereat_trace_and_classifies_decoding_error() {
        let eng_err = whereat::At::wrap(zencodecs::engine::EngineError::simple(
            zencodecs::engine::Stage::Inspect,
            zencodecs::engine::Failure::UnrecognizedFormat,
            "not an image",
        ))
        .at();
        let flow_err = map_engine_error(eng_err);
        assert_eq!(flow_err.kind, ErrorKind::ImageDecodingError);
        assert!(flow_err.message.contains("not an image"));
        assert!(
            flow_err.message.contains("whereat trace:") && flow_err.message.contains("mod.rs"),
            "whereat trace lost: {}",
            flow_err.message
        );
    }

    #[test]
    fn alloc_exhaustion_max_memory_limit_and_estimate_report() {
        // Encode a real valid 32x32 RGB PNG in memory via the png crate
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 32, 32);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            let pixels = vec![128u8; 32 * 32 * 3];
            writer.write_image_data(&pixels).expect("png data");
        }

        // 1. Verify v2/estimate reports real header-probed working set & pixels
        {
            let mut ctx = crate::Context::create().expect("context");
            ctx.set_input_registration_deferred(true);
            ctx.add_input_vector(0, png_bytes.clone()).expect("input");
            let env = br#"{"inputs":{"in":0},"outputs":{"out":1},"pipeline":{"steps":[{"decode":{"input":"in"}},{"encode":{"output":"out","format":"webp"}}]}}"#;
            let (resp, res) = ctx.message("v2/estimate", env);
            res.expect("v2/estimate should succeed");
            let v: serde_json::Value =
                serde_json::from_slice(&resp.response_json).expect("valid json");
            assert_eq!(v["data"]["estimated_pixels"], "1024");
            let ws: u64 = v["data"]["estimated_working_set_bytes"]
                .as_str()
                .expect("estimated_working_set_bytes")
                .parse()
                .expect("u64");
            assert!(ws >= 32 * 32 * 4, "working set too small: {ws}");
        }

        // 1b. Keep / Auto / Exact targets all get a per-output estimate sized to the constrained
        //     output (32x32 source + 16x16 output frame at 4 B/px = 5120 bytes live).
        for target in [
            r#""format":"keep""#,
            r#""format":"auto","allow":["avif","webp","jpeg"]"#,
            r#""format":"png""#,
        ] {
            let mut ctx = crate::Context::create().expect("context");
            ctx.set_input_registration_deferred(true);
            ctx.add_input_vector(0, png_bytes.clone()).expect("input");
            let env = format!(
                r#"{{"inputs":{{"in":0}},"outputs":{{"out":1}},"pipeline":{{"steps":[{{"decode":{{"input":"in"}}}},{{"geometry":{{"constrain":{{"mode":"within","width":16}}}}}},{{"encode":{{"output":"out",{target},"effort":"fast"}}}}]}}}}"#
            );
            let (resp, res) = ctx.message("v2/estimate", env.as_bytes());
            res.expect("v2/estimate should succeed");
            let v: serde_json::Value =
                serde_json::from_slice(&resp.response_json).expect("valid json");
            let ws: u64 = v["data"]["estimated_working_set_bytes"]
                .as_str()
                .expect("estimated_working_set_bytes")
                .parse()
                .expect("u64");
            assert_eq!(ws, (32 * 32 + 16 * 16) * 4, "{target}");
            let peak: u64 = v["data"]["estimated_peak_memory_bytes"]
                .as_str()
                .expect("estimated_peak_memory_bytes")
                .parse()
                .expect("u64");
            assert!(peak >= ws, "{target}: peak {peak} < working set {ws}");
        }

        // 2. Verify tight max_memory_bytes exhaustion rejects cleanly with SizeLimitExceeded + whereat trace
        let mut ctx = crate::Context::create().expect("context");
        ctx.set_input_registration_deferred(true);
        ctx.add_input_vector(0, png_bytes).expect("input");
        ctx.add_output_buffer(1).expect("output");
        let env = br#"{"inputs":{"in":0},"outputs":{"out":1},"limits":{"max_memory_bytes":16},"pipeline":{"steps":[{"decode":{"input":"in"}},{"encode":{"output":"out","format":"webp"}}]}}"#;
        let (_resp, res) = ctx.message("v2/execute", env);
        let err = res.expect_err("tight max_memory_bytes must reject cleanly without OOM/panic");
        assert_eq!(err.kind, ErrorKind::SizeLimitExceeded, "got: {:?}", err);
        assert!(
            err.message.contains("whereat trace:"),
            "expected whereat trace in exhaustion error, got: {}",
            err.message
        );
    }

    /// The same canonical `format:auto` request emits a fast-to-encode format at
    /// `effort:fast` and the caller's high-compression head at `effort:thorough`, and the
    /// `v2/execute` response's `outputs[0].mime` always matches the emitted bytes.
    #[test]
    fn v2_execute_format_auto_switches_content_type_by_effort() {
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, 48, 32);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            let pixels: Vec<u8> = (0..48 * 32 * 3).map(|i| (i * 7 % 251) as u8).collect();
            writer.write_image_data(&pixels).expect("png data");
        }
        let run = |encode: &str| -> (String, Vec<u8>) {
            let mut ctx = crate::Context::create().expect("context");
            ctx.set_input_registration_deferred(true);
            ctx.add_input_vector(0, png_bytes.clone()).expect("input");
            ctx.add_output_buffer(1).expect("output");
            let env = format!(
                r#"{{"inputs":{{"in":0}},"outputs":{{"out":1}},"pipeline":{{"steps":[{{"decode":{{"input":"in"}}}},{{"geometry":{{"constrain":{{"mode":"within","width":24}}}}}},{{"encode":{{"output":"out",{encode}}}}}]}}}}"#
            );
            let (resp, res) = ctx.message("v2/execute", env.as_bytes());
            res.unwrap_or_else(|e| panic!("v2/execute failed for {encode}: {e}"));
            let v: serde_json::Value = serde_json::from_slice(&resp.response_json).unwrap();
            let mime = v["data"]["outputs"][0]["mime"].as_str().expect("mime").to_string();
            let out = ctx.take_output_buffer(1).expect("output bytes");
            assert_eq!(
                crate::media::probe::detect_mime_type(&out),
                Some(mime.as_str()),
                "reported mime must match emitted bytes for {encode}"
            );
            (mime, out)
        };
        let allow = r#""format":"auto","allow":["avif","jxl","webp","jpeg","png"],"coding":{"calibrated_quality":80}"#;
        let (fast, _) = run(&format!(r#"{allow},"effort":"fast""#));
        assert_eq!(fast, "image/webp");
        let (thorough, _) = run(&format!(r#"{allow},"effort":"thorough""#));
        assert_eq!(thorough, "image/avif");
        let (balanced, _) = run(allow);
        assert_eq!(balanced, "image/avif");

        // No WebP accepted: fast falls back to JPEG, thorough to JXL when listed first.
        let jxl_jpeg = r#""format":"auto","allow":["jxl","jpeg"]"#;
        assert_eq!(run(&format!(r#"{jxl_jpeg},"effort":"fast""#)).0, "image/jpeg");
        assert_eq!(run(&format!(r#"{jxl_jpeg},"effort":"thorough""#)).0, "image/jxl");

        // Explicit formats ignore effort.
        assert_eq!(run(r#""format":"avif","effort":"fast""#).0, "image/avif");
    }
}
