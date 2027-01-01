use crate::errors::OutwardErrorBuffer;
use crate::flow::definitions::Graph;
use crate::for_other_imageflow_crates::preludes::external_without_std::*;
use crate::io::IoProxy;
use crate::{ErrorKind, FlowError, JsonResponse, Result};
use enough::{Stop, StopReason};
use imageflow_types::IoDirection;
use std::any::Any;
#[cfg(debug_assertions)]
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize};
use std::sync::Arc;
use std::sync::*;

use crate::allocation_container::AllocationContainer;
use crate::codecs::CodecInstanceContainer;
use crate::codecs::EnabledCodecs;
use crate::graphics::bitmaps::{Bitmap, BitmapKey, BitmapsContainer};
use imageflow_types::ImageInfo;

/// Boxed security policy state for per-context trusted policy and per-job active
/// security scoping. Kept behind `Option<Box<...>>` on [`Context`] so default
/// contexts pay 8 bytes on the stack and zero heap allocations.
#[derive(Clone, Debug, Default)]
struct SecurityPolicyState {
    /// Context-wide monotonic baseline set by the trusted host. Once set,
    /// neither `set_trusted_policy` nor inline job security may widen it.
    trusted_policy: Option<s::ExecutionSecurity>,
    /// Effective security installed only for the duration of one scoped job
    /// call; cleared automatically when the call returns.
    active_job_security: Option<s::ExecutionSecurity>,
}

fn intersect_frame_limit(
    upper: Option<s::FrameSizeLimit>,
    lower: Option<s::FrameSizeLimit>,
    field_name: &'static str,
) -> Result<Option<s::FrameSizeLimit>> {
    if let Some(l) = lower
        && (!l.megapixels.is_finite() || l.megapixels < 0.0)
    {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "{}.megapixels must be finite and non-negative, got {}",
            field_name,
            l.megapixels
        ));
    }
    Ok(match (upper, lower) {
        (Some(u), Some(l)) => Some(s::FrameSizeLimit {
            w: u.w.min(l.w),
            h: u.h.min(l.h),
            megapixels: f32::min(u.megapixels, l.megapixels),
        }),
        (Some(u), None) => Some(u),
        (None, Some(l)) => Some(l),
        (None, None) => None,
    })
}

fn intersect_opt_min<T: Ord + Copy>(upper: Option<T>, lower: Option<T>) -> Option<T> {
    match (upper, lower) {
        (Some(u), Some(l)) => Some(u.min(l)),
        (Some(u), None) => Some(u),
        (None, Some(l)) => Some(l),
        (None, None) => None,
    }
}

fn intersect_mem_budget(
    upper: Option<&s::MemBudgetPolicy>,
    lower: Option<&s::MemBudgetPolicy>,
) -> Option<Box<s::MemBudgetPolicy>> {
    match (upper, lower) {
        (None, None) => None,
        (Some(u), None) => Some(Box::new(u.clone())),
        (None, Some(l)) => Some(Box::new(l.clone())),
        (Some(u), Some(l)) => {
            let mut merged = s::MemBudgetPolicy::default();
            merged.require_est_bytes_below =
                intersect_opt_min(u.require_est_bytes_below, l.require_est_bytes_below);
            merged.require_est_max_bytes_below =
                intersect_opt_min(u.require_est_max_bytes_below, l.require_est_max_bytes_below);
            merged.require_tracked_bytes_below =
                intersect_opt_min(u.require_tracked_bytes_below, l.require_tracked_bytes_below);
            Some(Box::new(merged))
        }
    }
}

/// Monotonically intersect `lower` against `upper`.
///
/// Rejects widening `allow_io_filename` from denied/unset to `Some(true)`,
/// non-finite/negative `megapixels`, and `max_threads == Some(0)`. All scalar
/// limits take `min(upper, lower)` so a job can never relax an upper ceiling.
fn intersect_security(
    upper: &s::ExecutionSecurity,
    lower: &s::ExecutionSecurity,
) -> Result<s::ExecutionSecurity> {
    if lower.allow_io_filename == Some(true) && upper.allow_io_filename != Some(true) {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "Job security policy cannot enable allow_io_filename on a Context where \
             Filename IO is denied"
        ));
    }
    if lower.allow_smart_crop == Some(true) && upper.allow_smart_crop == Some(false) {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "Job security policy cannot enable allow_smart_crop on a Context where \
             smart cropping is denied"
        ));
    }
    if lower.allow_jpeg_restoration == Some(true) && upper.allow_jpeg_restoration == Some(false) {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "Job security policy cannot enable allow_jpeg_restoration on a Context where \
             JPEG restoration is denied"
        ));
    }
    let max_sr_input_megapixels = intersect_opt_min_f32(
        upper.max_sr_input_megapixels,
        lower.max_sr_input_megapixels,
        "max_sr_input_megapixels",
    )?;
    if lower.max_threads == Some(0) {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "ExecutionSecurity.max_threads must be >= 1 when specified"
        ));
    }
    let allow_io_filename = match (upper.allow_io_filename, lower.allow_io_filename) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), _) => Some(true),
        (None, None) => None,
        (None, Some(true)) => unreachable!("rejected above"),
    };
    let allow_smart_crop = match (upper.allow_smart_crop, lower.allow_smart_crop) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), _) | (_, Some(true)) => Some(true),
        (None, None) => None,
    };
    let allow_jpeg_restoration = match (upper.allow_jpeg_restoration, lower.allow_jpeg_restoration)
    {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), _) | (_, Some(true)) => Some(true),
        (None, None) => None,
    };
    let mut out = s::ExecutionSecurity::unspecified();
    out.max_decode_size =
        intersect_frame_limit(upper.max_decode_size, lower.max_decode_size, "max_decode_size")?;
    out.max_frame_size =
        intersect_frame_limit(upper.max_frame_size, lower.max_frame_size, "max_frame_size")?;
    out.max_encode_size =
        intersect_frame_limit(upper.max_encode_size, lower.max_encode_size, "max_encode_size")?;
    out.max_input_file_bytes =
        intersect_opt_min(upper.max_input_file_bytes, lower.max_input_file_bytes);
    out.max_json_bytes = intersect_opt_min(upper.max_json_bytes, lower.max_json_bytes);
    out.max_total_file_pixels =
        intersect_opt_min(upper.max_total_file_pixels, lower.max_total_file_pixels);
    out.max_threads = intersect_opt_min(upper.max_threads, lower.max_threads);
    out.mem_budget_policy = intersect_mem_budget(
        upper.mem_budget_policy.as_deref(),
        lower.mem_budget_policy.as_deref(),
    );
    out.codec_restrictions = crate::codecs::capabilities::intersect_codec_restrictions(
        upper.codec_restrictions.as_deref(),
        lower.codec_restrictions.as_deref(),
    )?;
    out.allow_io_filename = allow_io_filename;
    out.allow_smart_crop = allow_smart_crop;
    out.allow_jpeg_restoration = allow_jpeg_restoration;
    out.max_sr_input_megapixels = max_sr_input_megapixels;
    Ok(out)
}

fn validate_non_negative_f32(val: Option<f32>, field_name: &'static str) -> Result<Option<f32>> {
    if let Some(v) = val
        && (!v.is_finite() || v < 0.0)
    {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "{} must be finite and non-negative, got {}",
            field_name,
            v
        ));
    }
    Ok(val)
}

fn intersect_opt_min_f32(
    upper: Option<f32>,
    lower: Option<f32>,
    field_name: &'static str,
) -> Result<Option<f32>> {
    let u = validate_non_negative_f32(upper, field_name)?;
    let l = validate_non_negative_f32(lower, field_name)?;
    Ok(match (u, l) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    })
}

fn validate_frame_limit(
    limit: Option<s::FrameSizeLimit>,
    field_name: &'static str,
) -> Result<Option<s::FrameSizeLimit>> {
    if let Some(l) = limit
        && (!l.megapixels.is_finite() || l.megapixels < 0.0)
    {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "{}.megapixels must be finite and non-negative, got {}",
            field_name,
            l.megapixels
        ));
    }
    Ok(limit)
}

/// Apply inline job security over `defaults` when no host `trusted_policy` lock
/// has been installed on the `Context`.
///
/// Preserves ABI 3.0-3.2 compatibility: callers on an unlocked context can
/// specify higher (or lower) scalar resource limits for a single job without
/// mutating `Context.security` for subsequent jobs. `allow_io_filename` remains
/// strictly monotonic-deny so untrusted JSON can never enable filesystem I/O.
fn override_default_security(
    defaults: &s::ExecutionSecurity,
    inline: &s::ExecutionSecurity,
) -> Result<s::ExecutionSecurity> {
    if inline.allow_io_filename == Some(true) && defaults.allow_io_filename != Some(true) {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "Job security policy cannot enable allow_io_filename on a Context where \
             Filename IO is denied"
        ));
    }
    if inline.allow_smart_crop == Some(true) && defaults.allow_smart_crop == Some(false) {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "Job security policy cannot enable allow_smart_crop on a Context where \
             smart cropping is denied"
        ));
    }
    if inline.allow_jpeg_restoration == Some(true) && defaults.allow_jpeg_restoration == Some(false)
    {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "Job security policy cannot enable allow_jpeg_restoration on a Context where \
             JPEG restoration is denied"
        ));
    }
    let max_sr_input_megapixels =
        validate_non_negative_f32(inline.max_sr_input_megapixels, "max_sr_input_megapixels")?
            .or(defaults.max_sr_input_megapixels);
    if inline.max_threads == Some(0) {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "ExecutionSecurity.max_threads must be >= 1 when specified"
        ));
    }
    let allow_io_filename = match (defaults.allow_io_filename, inline.allow_io_filename) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), _) => Some(true),
        (None, None) => None,
        (None, Some(true)) => unreachable!("rejected above"),
    };
    let allow_smart_crop = match (defaults.allow_smart_crop, inline.allow_smart_crop) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), _) | (_, Some(true)) => Some(true),
        (None, None) => None,
    };
    let allow_jpeg_restoration =
        match (defaults.allow_jpeg_restoration, inline.allow_jpeg_restoration) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), _) | (_, Some(true)) => Some(true),
            (None, None) => None,
        };
    let mut out = s::ExecutionSecurity::unspecified();
    out.max_decode_size = validate_frame_limit(inline.max_decode_size, "max_decode_size")?
        .or(defaults.max_decode_size);
    out.max_frame_size =
        validate_frame_limit(inline.max_frame_size, "max_frame_size")?.or(defaults.max_frame_size);
    out.max_encode_size = validate_frame_limit(inline.max_encode_size, "max_encode_size")?
        .or(defaults.max_encode_size);
    out.max_input_file_bytes = inline.max_input_file_bytes.or(defaults.max_input_file_bytes);
    out.max_json_bytes = inline.max_json_bytes.or(defaults.max_json_bytes);
    out.max_total_file_pixels = inline.max_total_file_pixels.or(defaults.max_total_file_pixels);
    out.max_threads = inline.max_threads.or(defaults.max_threads);
    out.mem_budget_policy =
        inline.mem_budget_policy.clone().or_else(|| defaults.mem_budget_policy.clone());
    // Codec restrictions stay strictly monotonic even on an unlocked context so
    // an inline job can never re-enable a codec or format denied on Context.security.
    out.codec_restrictions = crate::codecs::capabilities::intersect_codec_restrictions(
        defaults.codec_restrictions.as_deref(),
        inline.codec_restrictions.as_deref(),
    )?;
    out.allow_io_filename = allow_io_filename;
    out.allow_smart_crop = allow_smart_crop;
    out.allow_jpeg_restoration = allow_jpeg_restoration;
    out.max_sr_input_megapixels = max_sr_input_megapixels;
    Ok(out)
}

/// Something of a god object (which is necessary for a reasonable FFI interface).
///
/// Size budget, enforced by `test_context_size` / `test_thread_safe_context_size` /
/// `test_calculate_context_heap_size` below: `Context` < 400 bytes on the stack,
/// `ThreadSafeContext` <= 560 (it is `Context` + 184 bytes of locks and the token),
/// and <= 1056 bytes / 6 allocations for stack + initial heap combined. Anything
/// added here — or to any type embedded here, notably
/// `imageflow_types::ExecutionSecurity` — is charged against that budget, so keep
/// cold/optional state boxed.
pub struct Context {
    pub debug_job_id: i32,
    pub next_stable_node_id: i32,
    pub next_graph_version: i32,
    pub max_calc_flatten_execute_passes: i32,
    pub graph_recording: s::Build001GraphRecording,
    cancellation_token: CancellationToken,

    /// Codecs, which in turn connect to I/O instances.
    /// Each slot is individually boxed so `CodecInstanceContainer` (and any
    /// lent output buffer pointer inside `CodecState::EncoderLent`) stays at a
    /// stable heap address across `Vec` reallocations — with zero `unsafe`.
    #[allow(clippy::vec_box)] // The boxes keep each slot's address stable when the Vec grows.
    pub(crate) codecs: Vec<Box<RefCell<CodecInstanceContainer>>>,
    /// A list of io_ids already in use
    pub io_id_list: RefCell<Vec<i32>>,

    pub enabled_codecs: EnabledCodecs,

    /// Context-scoped default security baseline. Never mutated by inline job
    /// `Build001.security` / `Execute001.security` blocks; read the effective
    /// policy via [`Self::current_security`].
    pub security: imageflow_types::ExecutionSecurity,

    /// Optional context-wide trusted policy and scoped per-job active security.
    policy_state: Option<Box<SecurityPolicyState>>,

    pub bitmaps: RefCell<crate::graphics::bitmaps::BitmapsContainer>,

    // NOTE: there is deliberately no `allocations` container here. Caller-visible
    // allocations (`imageflow_context_memory_allocate`/`_free`) are owned by
    // `ThreadSafeContext::allocations`; a second, never-read `RefCell<AllocationContainer>`
    // used to sit here and cost 32 bytes of the `Context` size budget above.
    /// Bitmap keys captured by CaptureBitmapKey nodes during graph execution.
    // The box is deliberate and is not a redundant indirection: `Context` has a
    // hard stack-size budget (see the type doc above, enforced by
    // `test_context_size`). `Option<Box<HashMap<..>>>` is 8 bytes; the unboxed
    // `Option<HashMap<..>>` clippy suggests here is 48, which alone is more than
    // the headroom the budget leaves. Nothing is allocated unless a
    // CaptureBitmapKey node actually runs.
    #[allow(clippy::box_collection)]
    captured_bitmap_keys: Option<Box<std::collections::HashMap<i32, BitmapKey>>>,
}

// This token is the shared state.
#[derive(Default)]
struct CancellationToken {
    flag: Arc<AtomicBool>,
    #[cfg(debug_assertions)]
    poll_countdown: Arc<AtomicI64>,
}

impl CancellationToken {
    // The blocking task will call this.
    #[cfg(debug_assertions)]
    #[inline]
    pub fn cancellation_requested(&self) -> bool {
        if self.flag.load(Ordering::Relaxed) {
            return true;
        }
        if self.poll_countdown.load(Ordering::Relaxed) == i64::MAX {
            return false; // No need to mutate, it's not been set
        }
        self.poll_countdown.fetch_sub(1, Ordering::Relaxed) < 1
    }

    #[inline]
    #[cfg(not(debug_assertions))]
    pub fn cancellation_requested(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }

    fn cancel_internal(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    #[cfg(not(debug_assertions))]
    pub fn new() -> CancellationToken {
        CancellationToken { flag: Arc::new(AtomicBool::new(false)) }
    }

    #[cfg(debug_assertions)]
    pub fn new() -> CancellationToken {
        CancellationToken {
            flag: Arc::new(AtomicBool::new(false)),
            poll_countdown: Arc::new(AtomicI64::new(i64::MAX)),
        }
    }

    #[cfg(debug_assertions)]
    pub fn request_cancellation_after_n_polls(&self, cancel_after_polls: i64) {
        self.poll_countdown.store(cancel_after_polls, Ordering::SeqCst);
        // eprintln!("Requesting cancellation after {} polls", cancel_after_polls);
        // eprintln!("Poll count remaining: {}", self.poll_countdown.load(Ordering::SeqCst));
    }
    #[cfg(debug_assertions)]
    pub fn request_cancellation_after_n_polls_remaining(&self) -> i64 {
        self.poll_countdown.load(Ordering::SeqCst)
    }
}

impl Clone for CancellationToken {
    fn clone(&self) -> Self {
        Self {
            flag: self.flag.clone(),
            #[cfg(debug_assertions)]
            poll_countdown: self.poll_countdown.clone(),
        }
    }
}

impl Stop for CancellationToken {
    #[inline]
    fn check(&self) -> std::result::Result<(), StopReason> {
        if self.cancellation_requested() {
            Err(StopReason::Cancelled)
        } else {
            Ok(())
        }
    }

    #[inline]
    fn should_stop(&self) -> bool {
        self.cancellation_requested()
    }
}

static NEXT_JOB_ID: AtomicI32 = AtomicI32::new(0);

// We need this for ABI callers to ensure safety
pub struct ThreadSafeContext {
    context: std::sync::RwLock<Context>,
    /// Buffer for errors presented to users of an FFI interface; locked separately from the context
    outward_error: std::sync::RwLock<OutwardErrorBuffer>,
    /// Need to be able to cancel when other tasks are running
    cancellation_token: CancellationToken,
    allocations: std::sync::Mutex<AllocationContainer>,
}
impl ThreadSafeContext {
    pub fn create_can_panic() -> Result<Box<ThreadSafeContext>> {
        let cancellation_token = CancellationToken::new();
        Ok(Box::new(ThreadSafeContext {
            context: std::sync::RwLock::new(Context::create_can_panic_unboxed(
                cancellation_token.clone(),
            )?),
            outward_error: std::sync::RwLock::new(OutwardErrorBuffer::new()),
            allocations: std::sync::Mutex::new(AllocationContainer::new()),
            cancellation_token,
        }))
    }
    pub fn create_cant_panic() -> Result<Box<ThreadSafeContext>> {
        std::panic::catch_unwind(ThreadSafeContext::create_can_panic)
            .unwrap_or_else(|_| Err(err_oom!())) //err_oom because it doesn't allocate anything.
    }

    pub fn request_cancellation(&self) {
        self.cancellation_token.cancel_internal();
        self.outward_error_mut()
            .try_set_error(nerror!(ErrorKind::OperationCancelled, "Cancellation was requested"));
    }
    #[cfg(debug_assertions)]
    pub fn request_cancellation_after_n_polls(&self, cancel_after_polls: i64) {
        self.cancellation_token.request_cancellation_after_n_polls(cancel_after_polls);
    }
    #[cfg(debug_assertions)]
    pub fn request_cancellation_after_n_polls_remaining(&self) -> i64 {
        self.cancellation_token.request_cancellation_after_n_polls_remaining()
    }

    pub fn outward_error(&self) -> RwLockReadGuard<'_, OutwardErrorBuffer> {
        self.outward_error.read().unwrap_or_else(PoisonError::into_inner)
    }
    pub fn outward_error_mut(&self) -> RwLockWriteGuard<'_, OutwardErrorBuffer> {
        self.outward_error.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Refuse to resume an engine operation after it unwinds while holding
    /// the context. Error reporting and freeing allocations remain available.
    pub fn context_mut_or_poisoned(&self) -> LockResult<RwLockWriteGuard<'_, Context>> {
        self.context.write()
    }
    pub fn context_mut_and_error_or_poisoned(
        &self,
    ) -> (RwLockWriteGuard<'_, OutwardErrorBuffer>, LockResult<RwLockWriteGuard<'_, Context>>) {
        let error = self.outward_error.write().unwrap_or_else(PoisonError::into_inner);
        let context = self.context.write();
        (error, context)
    }
    pub fn context_or_poisoned(&self) -> LockResult<RwLockWriteGuard<'_, Context>> {
        self.context.write()
    }
    /// Used by abi; should not panic
    pub fn abi_begin_terminate(&self) -> bool {
        if let Ok(mut result) = self.context_mut_or_poisoned() {
            let _ = result.destroy_without_drop();
        }
        true
    }

    /// Calculates the total size and count of all heap allocations in a new ThreadSafeContext
    /// Returns (total_bytes, num_allocations)
    ///
    /// This includes:
    /// - Initial heap allocations for collections (codecs, io_id_list, bitmaps, allocations)
    /// - Arc allocations for shared state
    ///
    /// Note: RwLock and Mutex store their contents inline, not on the heap
    pub(crate) fn calculate_heap_allocations() -> (usize, usize) {
        // Get Context's heap allocations (this is shared via RwLock but stored inline in ThreadSafeContext)
        let (context_bytes, context_allocs) = Context::calculate_heap_allocations();

        (
            context_bytes + std::mem::size_of::<ThreadSafeContext>()
                - std::mem::size_of::<Context>(),
            context_allocs,
        )
    }
    /// Allocates zeroed memory tracked by this context. The caller must ensure
    /// the returned pointer is eventually freed via `mem_free`.
    pub fn mem_calloc(
        &self,
        bytes: usize,
        alignment: usize,
        filename: Option<&str>,
        line: i32,
    ) -> Result<*mut u8> {
        let filename_str = filename.unwrap_or("[no filename provided]");

        let mut allocations = self.allocations.lock().unwrap_or_else(PoisonError::into_inner);

        let result = allocations.allocate(bytes, alignment).map_err(|e| {
            nerror!(
                ErrorKind::AllocationFailed,
                "Failed to allocate {} bytes with alignment {}: {:?}\n{}:{}",
                bytes,
                alignment,
                e,
                filename_str,
                line
            )
        })?;
        Ok(result)
    }

    /// Frees memory previously allocated by `mem_calloc` on this context.
    /// Returns true if the pointer was found and freed.
    pub fn mem_free(&self, ptr: *const u8) -> bool {
        self.allocations.lock().unwrap_or_else(PoisonError::into_inner).free(ptr)
    }
}

#[cfg(test)]
mod unwind_tests {
    use super::*;

    #[test]
    fn support_locks_recover_while_the_interrupted_engine_is_refused() {
        let context = ThreadSafeContext::create_can_panic().unwrap();
        let allocation = context.mem_calloc(64, 64, None, 0).unwrap();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _error = context.outward_error.write().unwrap_or_else(PoisonError::into_inner);
            let _engine = context.context.write().unwrap_or_else(PoisonError::into_inner);
            let _allocations = context.allocations.lock().unwrap_or_else(PoisonError::into_inner);
            panic!("interrupted context operation");
        }));
        assert!(panic.is_err());
        assert!(context.context_mut_or_poisoned().is_err());
        assert!(!context.outward_error().has_error());
        assert!(context.mem_free(allocation));
        assert!(context.mem_free(context.mem_calloc(64, 64, None, 0).unwrap()));
    }
}

// impl drop for ThreadSafeContext and try to lock on allocations, context, and error to avoid bad references
// We don't care about panics, that should be handled.
impl Drop for ThreadSafeContext {
    fn drop(&mut self) {
        drop(self.allocations.lock());
        drop(self.context.write());
        drop(self.outward_error.write());
    }
}

impl Context {
    pub fn create() -> Result<Box<Context>> {
        Context::create_cant_panic()
    }

    pub fn create_can_panic() -> Result<Box<Context>> {
        Ok(Box::new(Context {
            debug_job_id: NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed),
            next_graph_version: 0,
            next_stable_node_id: 0,
            max_calc_flatten_execute_passes: 40,
            graph_recording: s::Build001GraphRecording::off(),
            codecs: Vec::with_capacity(Self::default_codecs_capacity()),
            io_id_list: RefCell::new(Vec::with_capacity(Self::default_codecs_capacity())),
            cancellation_token: CancellationToken::new(),
            enabled_codecs: EnabledCodecs::default(),
            bitmaps: RefCell::new(
                crate::graphics::bitmaps::BitmapsContainer::with_default_capacity(),
            ),
            security: imageflow_types::ExecutionSecurity::sane_defaults(),
            policy_state: None,
            captured_bitmap_keys: None,
        }))
    }
    fn default_codecs_capacity() -> usize {
        2
    }
    fn create_can_panic_unboxed(cancellation_token: CancellationToken) -> Result<Context> {
        Ok(Context {
            debug_job_id: NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed),
            next_graph_version: 0,
            next_stable_node_id: 0,
            max_calc_flatten_execute_passes: 40,
            graph_recording: s::Build001GraphRecording::off(),
            codecs: Vec::with_capacity(Self::default_codecs_capacity()),
            io_id_list: RefCell::new(Vec::with_capacity(Self::default_codecs_capacity())),
            cancellation_token,
            enabled_codecs: EnabledCodecs::default(),
            bitmaps: RefCell::new(
                crate::graphics::bitmaps::BitmapsContainer::with_default_capacity(),
            ),
            security: imageflow_types::ExecutionSecurity::sane_defaults(),
            policy_state: None,
            captured_bitmap_keys: None,
        })
    }
    fn create_with_cancellation_token_and_can_panic(
        cancellation_token: CancellationToken,
    ) -> Result<Box<Context>> {
        Ok(Box::new(Context {
            debug_job_id: NEXT_JOB_ID.fetch_add(1, Ordering::Relaxed),
            next_graph_version: 0,
            next_stable_node_id: 0,
            max_calc_flatten_execute_passes: 40,
            graph_recording: s::Build001GraphRecording::off(),
            codecs: Vec::with_capacity(Self::default_codecs_capacity()),
            io_id_list: RefCell::new(Vec::with_capacity(Self::default_codecs_capacity())),
            cancellation_token,
            enabled_codecs: EnabledCodecs::default(),
            bitmaps: RefCell::new(
                crate::graphics::bitmaps::BitmapsContainer::with_default_capacity(),
            ),
            security: imageflow_types::ExecutionSecurity::sane_defaults(),
            policy_state: None,
            captured_bitmap_keys: None,
        }))
    }

    pub fn create_cant_panic() -> Result<Box<Context>> {
        std::panic::catch_unwind(|| {
            // Upgrade backtraces
            // Disable backtraces for debugging across the FFI boundary
            //imageflow_helpers::debug::upgrade_panic_hook_once_if_backtraces_wanted();

            Context::create_can_panic()
        })
        .unwrap_or_else(|_| Err(err_oom!())) //err_oom because it doesn't allocate anything.
    }
    pub fn destroy_without_drop(&mut self) -> Result<()> {
        self.codecs.clear();
        Ok(())
    }

    pub fn destroy(mut self) -> Result<()> {
        self.codecs.clear();
        Ok(())
    }

    #[inline]
    pub fn stop(&self) -> &dyn Stop {
        &self.cancellation_token
    }

    /// An owned, cloneable cancellation token for codec jobs that take ownership
    /// of a stop signal (zencodec `SharedPulse`). Shares the same atomic flag
    /// as [`Context::stop`] with zero extra allocations.
    #[cfg(any(
        feature = "bmp",
        feature = "gif",
        feature = "tiff",
        feature = "ico",
        feature = "raw"
    ))]
    #[inline]
    pub(crate) fn cancellation_token(&self) -> impl Stop + Clone + 'static {
        self.cancellation_token.clone()
    }

    /// Return the effective [`EnabledCodecs`] for this context after applying
    /// any active `codec_restrictions` from `current_security()`.
    pub fn effective_codecs(&self) -> EnabledCodecs {
        // Inside `with_job_security`, `self.enabled_codecs` is already narrowed
        // for the active job's `codec_restrictions`.
        if self.policy_state.as_ref().is_some_and(|st| st.active_job_security.is_some()) {
            return self.enabled_codecs.clone();
        }
        if let Some(ref r) = self.current_security().codec_restrictions {
            crate::codecs::capabilities::filter_enabled_codecs(&self.enabled_codecs, r)
                .unwrap_or_else(|_| EnabledCodecs {
                    decoders: Default::default(),
                    encoders: Default::default(),
                })
        } else {
            self.enabled_codecs.clone()
        }
    }

    pub fn message(&mut self, method: &str, json: &[u8]) -> (JsonResponse, Result<()>) {
        crate::json::invoke_with_json_error(self, method, json)
    }

    /// Like [`Context::message`], but returns `(None, Err(e))` without
    /// allocating a JSON error envelope when `e.kind.is_oom()`.
    pub fn message_optional_json(
        &mut self,
        method: &str,
        json: &[u8],
    ) -> (Option<JsonResponse>, Result<()>) {
        crate::json::invoke_with_optional_json_error(self, method, json)
    }

    pub fn borrow_bitmaps_mut(&self) -> Result<RefMut<'_, BitmapsContainer>> {
        return_if_cancelled!(self);
        self.bitmaps.try_borrow_mut().map_err(|e| {
            nerror!(ErrorKind::FailedBorrow, "Failed to mutably borrow bitmaps collection: {:?}", e)
        })
    }
    pub fn borrow_bitmaps(&self) -> Result<Ref<'_, BitmapsContainer>> {
        return_if_cancelled!(self);
        self.bitmaps.try_borrow().map_err(|e| {
            nerror!(ErrorKind::FailedBorrow, "Failed to borrow bitmaps collection: {:?}", e)
        })
    }

    pub fn io_id_present(&self, io_id: i32) -> bool {
        self.io_id_list.borrow().contains(&io_id)
    }

    fn add_io(&mut self, io: IoProxy, io_id: i32, direction: IoDirection) -> Result<()> {
        let codec_value =
            CodecInstanceContainer::create(self, io, io_id, direction).map_err(|e| e.track())?;
        self.io_id_list.borrow_mut().push(io_id);
        self.codecs.push(Box::new(RefCell::new(codec_value)));
        Ok(())
    }

    /// Move the output buffer out as an owned `Vec<u8>`, avoiding any copy.
    /// After this call, the buffer is consumed — further access will error.
    pub fn take_output_buffer(&mut self, io_id: i32) -> Result<Vec<u8>> {
        let mut codec = self.get_codec(io_id).map_err(|e| e.track())?;
        codec.take_output_buffer().map_err(|e| e.track())
    }

    /// Return raw pointer + length to the output buffer for C ABI use.
    /// The buffer transitions to `Lent` state — kept alive, but `take` is blocked.
    ///
    /// The returned pointer is valid as long as this `Context` is alive and
    /// `take_output_buffer` is not called for this `io_id`.
    /// Dereferencing the pointer is the caller's responsibility (unsafe at use site).
    pub fn get_output_buffer_ptr(&mut self, io_id: i32) -> Result<(*const u8, usize)> {
        let mut codec = self.get_codec(io_id).map_err(|e| e.track())?;
        codec.output_buffer_raw_parts().map_err(|e| e.track())
    }

    /// Retrieve a BitmapKey captured by a CaptureBitmapKey node during execution.
    pub fn get_captured_bitmap_key(&self, capture_id: i32) -> Option<BitmapKey> {
        self.captured_bitmap_keys.as_ref()?.get(&capture_id).copied()
    }

    pub fn is_bitmap_key_captured(&self, key: BitmapKey) -> bool {
        self.captured_bitmap_keys
            .as_ref()
            .is_some_and(|map| map.values().any(|&captured| captured == key))
    }

    /// Insert a captured BitmapKey (called by CaptureBitmapKey node during execution).
    pub fn insert_captured_bitmap_key(&mut self, capture_id: i32, key: BitmapKey) {
        self.captured_bitmap_keys
            .get_or_insert_with(|| Box::new(std::collections::HashMap::new()))
            .insert(capture_id, key);
    }

    pub fn add_file(&mut self, io_id: i32, direction: IoDirection, path: &str) -> Result<()> {
        let io = IoProxy::file_with_mode(self, io_id, path, direction).map_err(|e| e.track())?;
        self.add_io(io, io_id, direction).map_err(|e| e.track())
    }

    pub fn add_copied_input_buffer(&mut self, io_id: i32, bytes: &[u8]) -> Result<()> {
        let io = IoProxy::copy_slice(self, io_id, bytes).map_err(|e| e.track())?;

        self.add_io(io, io_id, IoDirection::In).map_err(|e| e.track())
    }
    pub fn add_input_vector(&mut self, io_id: i32, bytes: Vec<u8>) -> Result<()> {
        let io = IoProxy::read_vec(self, io_id, bytes).map_err(|e| e.track())?;

        self.add_io(io, io_id, IoDirection::In).map_err(|e| e.track())
    }

    /// Zero-copy: borrows `bytes` without copying.
    /// The `'static` lifetime means callers must guarantee the data outlives the Context.
    pub fn add_input_bytes(&mut self, io_id: i32, bytes: &'static [u8]) -> Result<()> {
        self.add_input_buffer(io_id, bytes)
    }

    /// Zero-copy: borrows `bytes` without copying.
    /// The `'static` lifetime means callers must guarantee the data outlives the Context.
    /// In practice, the ABI layer (imageflow_abi) uses transmute to erase the real lifetime.
    pub fn add_input_buffer(&mut self, io_id: i32, bytes: &'static [u8]) -> Result<()> {
        let io = IoProxy::read_slice(self, io_id, bytes).map_err(|e| e.track())?;

        self.add_io(io, io_id, IoDirection::In).map_err(|e| e.track())
    }

    pub fn add_output_buffer(&mut self, io_id: i32) -> Result<()> {
        let io = IoProxy::create_output_buffer(self, io_id).map_err(|e| e.track())?;

        self.add_io(io, io_id, IoDirection::Out).map_err(|e| e.track())
    }

    fn swap_dimensions_by_exif(&mut self, io_id: i32, image_info: &mut ImageInfo) -> Result<()> {
        let exif_maybe = self
            .get_codec(io_id)
            .map_err(|e| e.track())?
            .ensure_decoder(self)
            .map_err(|e| e.track())?
            .get_exif_rotation_flag(self)
            .map_err(|e| e.track())?;

        if let Some(exif_flag) = exif_maybe
            && (5..=8).contains(&exif_flag)
        {
            std::mem::swap(&mut image_info.image_width, &mut image_info.image_height);
        }
        Ok(())
    }

    pub fn get_unscaled_unrotated_image_info(&self, io_id: i32) -> Result<s::ImageInfo> {
        self.get_codec(io_id)
            .map_err(|e| e.track())?
            .ensure_decoder(self)
            .map_err(|e| e.track())?
            .get_unscaled_image_info(self)
            .map_err(|e| e.track())
    }

    pub fn get_unscaled_rotated_image_info(&mut self, io_id: i32) -> Result<s::ImageInfo> {
        let mut image_info =
            self.get_unscaled_unrotated_image_info(io_id).map_err(|e| e.track())?;

        self.swap_dimensions_by_exif(io_id, &mut image_info)?;
        Ok(image_info)
    }

    pub fn get_image_decodes(&mut self) -> Vec<s::DecodeResult> {
        let io_ids = self.io_id_list.borrow().to_vec();

        let mut results: Vec<_> = io_ids
            .iter()
            .filter_map(|io_id| {
                if let Ok(info) = self.get_unscaled_rotated_image_info(*io_id) {
                    Some(imageflow_types::DecodeResult {
                        io_id: *io_id,
                        preferred_extension: info.preferred_extension,
                        preferred_mime_type: info.preferred_mime_type,
                        w: info.image_width,
                        h: info.image_height,
                    })
                } else {
                    None
                }
            })
            .collect();
        results.sort_by_key(|r| r.io_id);
        results
    }

    pub fn get_scaled_unrotated_image_info(&mut self, io_id: i32) -> Result<s::ImageInfo> {
        self.get_codec(io_id)
            .map_err(|e| e.track())?
            .ensure_decoder(self)
            .map_err(|e| e.track())?
            .get_scaled_image_info(self)
            .map_err(|e| e.track())
    }

    pub fn get_scaled_rotated_image_info(&mut self, io_id: i32) -> Result<s::ImageInfo> {
        let mut image_info = self.get_scaled_unrotated_image_info(io_id).map_err(|e| e.track())?;

        self.swap_dimensions_by_exif(io_id, &mut image_info)?;
        Ok(image_info)
    }

    pub fn tell_decoder(&mut self, io_id: i32, tell: s::DecoderCommand) -> Result<()> {
        self.get_codec(io_id)
            .map_err(|e| e.track())?
            .ensure_decoder(self)
            .map_err(|e| e.track())?
            .tell_decoder(self, tell)
            .map_err(|e| e.track())
    }

    pub fn get_exif_rotation_flag(&mut self, io_id: i32) -> Result<Option<i32>> {
        self.get_codec(io_id)
            .map_err(|e| e.track())?
            .ensure_decoder(self)
            .map_err(|e| e.track())?
            .get_exif_rotation_flag(self)
            .map_err(|e| e.track())
    }

    pub fn get_codec(&self, io_id: i32) -> Result<RefMut<'_, CodecInstanceContainer>> {
        let mut borrow_errors = 0;
        for slot in &self.codecs {
            match slot.try_borrow_mut() {
                Ok(container) => {
                    if container.io_id == io_id {
                        return Ok(container);
                    }
                }
                Err(_) => {
                    borrow_errors += 1;
                }
            }
        }
        if borrow_errors > 0 {
            Err(nerror!(ErrorKind::FailedBorrow, "Could not locate codec by io_id {}; some codecs were exclusively borrowed by another scope.", io_id))
        } else {
            Err(nerror!(
                ErrorKind::IoIdNotFound,
                "No codec with io_id {}; all codecs searched.",
                io_id
            ))
        }
    }

    /// Finalize and flush all active encoders on this context so deferred
    /// trailers (e.g. WebP/GIF/JXL/AVIF animation finish) and `BufWriter<File>`
    /// outputs are written to disk before returning from a job.
    pub(crate) fn finalize_all_encoders(&self) -> Result<()> {
        for slot in &self.codecs {
            let mut container = slot.try_borrow_mut().map_err(|_| {
                nerror!(
                    ErrorKind::FailedBorrow,
                    "Could not finalize encoder; codec was exclusively borrowed by another scope."
                )
            })?;
            // Skip slots that failed or were finalized in earlier jobs on this
            // Context; reading or writing those specific io_ids still returns
            // their preserved failure/state via `finalize_encoder()`.
            if container.has_active_encoder() {
                container.finalize_encoder().map_err(|e| e.track())?;
            }
        }
        Ok(())
    }

    pub fn build_1(&mut self, parsed: s::Build001) -> Result<s::ResponsePayload> {
        let job_result = self.build_inner(parsed).map_err(|e| e.track())?;
        Ok(s::ResponsePayload::BuildResult(job_result))
    }

    /// For executing a complete job
    pub(crate) fn build_inner(&mut self, parsed: s::Build001) -> Result<s::JobResult> {
        let g = crate::parsing::GraphTranslator::new()
            .translate_framewise(parsed.framewise)
            .map_err(|e| e.track())?;

        let inline_security = if let Some(s::Build001Config { graph_recording, security, .. }) =
            parsed.builder_config
        {
            if let Some(r) = graph_recording {
                self.configure_graph_recording(r);
            }
            security
        } else {
            None
        };

        let io = parsed.io;
        self.with_job_security(inline_security, move |ctx| {
            crate::parsing::IoTranslator {}.add_all(ctx, io.clone())?;

            let decodes = ctx.get_image_decodes();

            let (perf, raw_encodes, warnings) = {
                let mut engine = crate::flow::execution_engine::Engine::create(ctx, g);
                let perf = engine.execute_many().map_err(|e| e.track())?;
                let raw_encodes = engine.collect_encode_results();
                let warnings = engine.take_warnings();
                (perf, raw_encodes, warnings)
            };
            ctx.finalize_all_encoders().map_err(|e| e.track())?;
            let encodes =
                crate::flow::execution_engine::augment_encode_results(ctx, raw_encodes, &io)
                    .map_err(|e| e.track())?;

            Ok(s::JobResult { decodes, encodes, performance: Some(perf), warnings })
        })
    }

    pub fn configure_graph_recording(&mut self, recording: s::Build001GraphRecording) {
        let allow_fs = self.current_security().allow_io_filename == Some(true);
        let in_ci = std::env::var("CI").map(|s| s.to_uppercase()) == Ok("TRUE".to_owned());
        let r = if !allow_fs || in_ci { s::Build001GraphRecording::off() } else { recording };
        self.graph_recording = r;
    }

    /// Return the effective [`ExecutionSecurity`] governing the current operation.
    ///
    /// Inside `build_inner` / `execute_inner`, this reflects the per-job
    /// monotonic intersection (`trusted_policy ∩ default_security ∩ inline`).
    /// Outside a job, it returns `trusted_policy` if installed, else
    /// `self.security`.
    pub fn current_security(&self) -> &s::ExecutionSecurity {
        if let Some(ref state) = self.policy_state {
            if let Some(ref active) = state.active_job_security {
                return active;
            }
            if let Some(ref trusted) = state.trusted_policy {
                return trusted;
            }
        }
        &self.security
    }

    /// Install or monotonically narrow a context-wide trusted security policy.
    ///
    /// Once set, subsequent calls to `set_trusted_policy` and inline per-job
    /// `Build001.security` / `Execute001.security` blocks can only narrow this
    /// baseline — never widen it.
    pub fn set_trusted_policy(&mut self, policy: s::ExecutionSecurity) -> Result<()> {
        let upper = self
            .policy_state
            .as_ref()
            .and_then(|s| s.trusted_policy.as_ref())
            .unwrap_or(&self.security);
        let merged = intersect_security(upper, &policy).map_err(|e| e.track())?;
        let state =
            self.policy_state.get_or_insert_with(|| Box::new(SecurityPolicyState::default()));
        state.trusted_policy = Some(merged);
        Ok(())
    }

    /// Explicitly enable or disable `IoEnum::Filename` filesystem access on this
    /// trusted `Context`.
    ///
    /// `ExecutionSecurity::sane_defaults()` denies `Filename` IO (`Some(false)`).
    /// Trusted callers with deliberate filesystem access (such as `imageflow_tool`)
    /// call `set_allow_io_filename(true)` at Context setup. Untrusted JSON jobs
    /// are monotonically intersected per-job and can never widen a denied context.
    pub fn set_allow_io_filename(&mut self, allow: bool) {
        self.security.allow_io_filename = Some(allow);
        if !allow
            && let Some(ref mut state) = self.policy_state
            && let Some(ref mut trusted) = state.trusted_policy
        {
            trusted.allow_io_filename = Some(false);
        }
    }

    /// Validate and apply security configuration to `Context.security` (and
    /// monotonically tighten `trusted_policy` if already installed), returning
    /// an error on invalid scalar values or codec restriction syntax instead of
    /// silently dropping fields.
    pub fn try_configure_security(&mut self, s: s::ExecutionSecurity) -> Result<()> {
        let _ = validate_frame_limit(s.max_decode_size, "max_decode_size")?;
        let _ = validate_frame_limit(s.max_frame_size, "max_frame_size")?;
        let _ = validate_frame_limit(s.max_encode_size, "max_encode_size")?;
        if s.max_threads == Some(0) {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "ExecutionSecurity.max_threads must be >= 1 when specified"
            ));
        }
        if let Some(ref r) = s.codec_restrictions {
            let _ = crate::codecs::capabilities::intersect_codec_restrictions(None, Some(r))?;
        }
        if let Some(ref mut state) = self.policy_state
            && let Some(ref mut trusted) = state.trusted_policy
        {
            let mut tighten = s.clone();
            if tighten.allow_io_filename == Some(true) {
                tighten.allow_io_filename = None;
            }
            *trusted = intersect_security(trusted, &tighten).map_err(|e| e.track())?;
        }
        self.apply_security_fields_to_default(s);
        Ok(())
    }

    fn apply_security_fields_to_default(&mut self, s: s::ExecutionSecurity) {
        if let Some(decode) = s.max_decode_size
            && validate_frame_limit(Some(decode), "max_decode_size").is_ok()
        {
            self.security.max_decode_size = Some(decode);
        }
        if let Some(frame) = s.max_frame_size
            && validate_frame_limit(Some(frame), "max_frame_size").is_ok()
        {
            self.security.max_frame_size = Some(frame);
        }
        if let Some(encode) = s.max_encode_size
            && validate_frame_limit(Some(encode), "max_encode_size").is_ok()
        {
            self.security.max_encode_size = Some(encode);
        }
        if s.max_input_file_bytes.is_some() {
            self.security.max_input_file_bytes = s.max_input_file_bytes;
        }
        if s.max_json_bytes.is_some() {
            self.security.max_json_bytes = s.max_json_bytes;
        }
        if s.max_total_file_pixels.is_some() {
            self.security.max_total_file_pixels = s.max_total_file_pixels;
        }
        if let Some(t) = s.max_threads
            && t >= 1
        {
            self.security.max_threads = Some(t);
        }
        if s.mem_budget_policy.is_some() {
            self.security.mem_budget_policy = s.mem_budget_policy;
        }
        if let Some(ref r) = s.codec_restrictions
            && crate::codecs::capabilities::intersect_codec_restrictions(None, Some(r)).is_ok()
        {
            self.security.codec_restrictions = s.codec_restrictions;
        }
        // Monotonic-deny on allow_io_filename: configure_security can only
        // tighten to Some(false), never widen back to Some(true). Trusted
        // callers must use `set_allow_io_filename(true)`.
        if s.allow_io_filename == Some(false) {
            self.security.allow_io_filename = Some(false);
        }
        if s.allow_smart_crop == Some(false) {
            self.security.allow_smart_crop = Some(false);
        }
        if s.allow_jpeg_restoration == Some(false) {
            self.security.allow_jpeg_restoration = Some(false);
        }
        if let Some(sr_mp) = s.max_sr_input_megapixels
            && validate_non_negative_f32(Some(sr_mp), "max_sr_input_megapixels").is_ok()
        {
            self.security.max_sr_input_megapixels = Some(sr_mp);
        }
    }

    pub fn configure_security(&mut self, s: s::ExecutionSecurity) {
        if let Some(ref mut state) = self.policy_state
            && let Some(ref mut trusted) = state.trusted_policy
        {
            // Apply each valid tightening field individually so one invalid
            // field (e.g. `max_threads: Some(0)`) cannot discard valid
            // tightening on other fields.
            if let Ok(merged) =
                intersect_frame_limit(trusted.max_decode_size, s.max_decode_size, "max_decode_size")
            {
                trusted.max_decode_size = merged;
            }
            if let Ok(merged) =
                intersect_frame_limit(trusted.max_frame_size, s.max_frame_size, "max_frame_size")
            {
                trusted.max_frame_size = merged;
            }
            if let Ok(merged) =
                intersect_frame_limit(trusted.max_encode_size, s.max_encode_size, "max_encode_size")
            {
                trusted.max_encode_size = merged;
            }
            trusted.max_input_file_bytes =
                intersect_opt_min(trusted.max_input_file_bytes, s.max_input_file_bytes);
            trusted.max_json_bytes = intersect_opt_min(trusted.max_json_bytes, s.max_json_bytes);
            trusted.max_total_file_pixels =
                intersect_opt_min(trusted.max_total_file_pixels, s.max_total_file_pixels);
            if s.max_threads != Some(0) {
                trusted.max_threads = intersect_opt_min(trusted.max_threads, s.max_threads);
            }
            trusted.mem_budget_policy = intersect_mem_budget(
                trusted.mem_budget_policy.as_deref(),
                s.mem_budget_policy.as_deref(),
            );
            if let Ok(merged) = crate::codecs::capabilities::intersect_codec_restrictions(
                trusted.codec_restrictions.as_deref(),
                s.codec_restrictions.as_deref(),
            ) {
                trusted.codec_restrictions = merged;
            }
            if s.allow_io_filename == Some(false) {
                trusted.allow_io_filename = Some(false);
            }
            if s.allow_smart_crop == Some(false) {
                trusted.allow_smart_crop = Some(false);
            }
            if s.allow_jpeg_restoration == Some(false) {
                trusted.allow_jpeg_restoration = Some(false);
            }
            if let Ok(merged) = intersect_opt_min_f32(
                trusted.max_sr_input_megapixels,
                s.max_sr_input_megapixels,
                "max_sr_input_megapixels",
            ) {
                trusted.max_sr_input_megapixels = merged;
            }
        }
        self.apply_security_fields_to_default(s);
    }

    /// Compute the effective per-job security without mutating `Context`
    /// defaults or `trusted_policy`.
    ///
    /// When a host `trusted_policy` has been installed via `set_trusted_policy`,
    /// inline limits are monotonically intersected against it (can only narrow).
    /// Otherwise (unlocked default context), inline scalar limits override
    /// `self.security` for that single job only so ABI 3.0-3.2 callers can still
    /// raise default frame/decode ceilings, while `allow_io_filename` remains
    /// strictly monotonic-deny.
    fn compute_effective_job_security(
        &self,
        inline: s::ExecutionSecurity,
    ) -> Result<s::ExecutionSecurity> {
        if let Some(trusted) = self.policy_state.as_ref().and_then(|st| st.trusted_policy.as_ref())
        {
            intersect_security(trusted, &inline).map_err(|e| e.track())
        } else {
            override_default_security(&self.security, &inline).map_err(|e| e.track())
        }
    }

    /// Execute `f` with `inline` security and effective `codec_restrictions`
    /// scoped strictly to this call.
    ///
    /// Restores the prior `active_job_security` and `enabled_codecs` on `Ok`,
    /// `Err`, and panic unwind via an RAII drop guard, so inline job security
    /// never leaks across jobs on the same `Context`. When `inline` is `None`
    /// and the baseline security has no `codec_restrictions`, performs zero
    /// allocations.
    pub(crate) fn with_job_security<T>(
        &mut self,
        inline: Option<s::ExecutionSecurity>,
        f: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let computed = match inline {
            Some(job_sec) => Some(self.compute_effective_job_security(job_sec)?),
            None => None,
        };

        let restrictions_ref = match computed.as_ref() {
            Some(eff) => eff.codec_restrictions.as_deref(),
            None => self.current_security().codec_restrictions.as_deref(),
        };

        let filtered_codecs = match restrictions_ref {
            Some(r) => Some(
                crate::codecs::capabilities::filter_enabled_codecs(&self.enabled_codecs, r)
                    .map_err(|e| e.track())?,
            ),
            None => None,
        };

        let needs_state_update = computed.is_some();
        let prev_security = if let Some(eff) = computed {
            let state =
                self.policy_state.get_or_insert_with(|| Box::new(SecurityPolicyState::default()));
            state.active_job_security.replace(eff)
        } else {
            None
        };
        let prev_codecs =
            filtered_codecs.map(|filtered| std::mem::replace(&mut self.enabled_codecs, filtered));

        struct JobScopeGuard<'a> {
            ctx: &'a mut Context,
            restore_state: bool,
            prev_security: Option<s::ExecutionSecurity>,
            prev_codecs: Option<EnabledCodecs>,
        }
        impl Drop for JobScopeGuard<'_> {
            fn drop(&mut self) {
                if let Some(codecs) = self.prev_codecs.take() {
                    self.ctx.enabled_codecs = codecs;
                }
                if self.restore_state
                    && let Some(ref mut state) = self.ctx.policy_state
                {
                    state.active_job_security = self.prev_security.take();
                }
            }
        }

        let guard = JobScopeGuard {
            ctx: self,
            restore_state: needs_state_update,
            prev_security,
            prev_codecs,
        };
        f(guard.ctx)
    }

    /// For executing an operation graph (assumes you have already configured the context with IO sources/destinations as needed)
    pub fn execute_1(&mut self, what: s::Execute001) -> Result<s::ResponsePayload> {
        let job_result = self.execute_inner(what).map_err(|e| e.track())?;
        Ok(s::ResponsePayload::JobResult(job_result))
    }
    pub(crate) fn execute_inner(&mut self, what: s::Execute001) -> Result<s::JobResult> {
        let g = crate::parsing::GraphTranslator::new()
            .translate_framewise(what.framewise)
            .map_err(|e| e.track())?;
        if let Some(r) = what.graph_recording {
            self.configure_graph_recording(r);
        }
        let inline_security = what.security;
        self.with_job_security(inline_security, move |ctx| {
            let decodes = ctx.get_image_decodes();

            let (perf, encodes, warnings) = {
                let mut engine = crate::flow::execution_engine::Engine::create(ctx, g);
                let perf = engine.execute_many().map_err(|e| e.track())?;
                let encodes = engine.collect_encode_results();
                let warnings = engine.take_warnings();
                (perf, encodes, warnings)
            };
            ctx.finalize_all_encoders().map_err(|e| e.track())?;

            Ok(s::JobResult { decodes, encodes, performance: Some(perf), warnings })
        })
    }

    pub fn get_version_info(&self) -> Result<s::VersionInfo> {
        Context::get_version_info_static()
    }
    pub(crate) fn get_version_info_static() -> Result<s::VersionInfo> {
        Ok(s::VersionInfo {
            long_version_string: imageflow_types::version::one_line_version().to_string(),
            last_git_commit: imageflow_types::version::last_commit().to_string(),
            dirty_working_tree: imageflow_types::version::dirty(),
            build_date: imageflow_types::version::get_build_date().to_string(),
            git_tag: imageflow_types::version::get_build_env_value("GIT_OPTIONAL_TAG")
                .to_owned()
                .map(|s| s.to_string()),
            git_describe_always: imageflow_types::version::get_build_env_value(
                "GIT_DESCRIBE_ALWAYS",
            )
            .or(Some(""))
            .unwrap()
            .to_owned(),
        })
    }

    /// Calculates the total size and count of all stack andheap allocations in a new Context
    /// Returns (total_bytes, num_allocations)
    ///
    /// This includes:
    /// - Initial capacity allocations for collections (codecs, io_id_list, bitmaps, allocations)
    /// - Arc allocation for shared state (cancellation_token)
    ///
    /// Note: RefCell stores its contents inline, not on the heap
    ///
    /// `enabled_codecs` deliberately contributes nothing: both of its lists are
    /// `TinyVec`s whose inline capacity holds every codec the build registers,
    /// so no allocation happens. That is not free by accident — the decoder list
    /// used to spill on every context, an allocation this function never
    /// modelled. `codecs::enabled_codecs_size_tests::enabled_codecs_fit_inline_in_all_builds`
    /// keeps it inline.
    pub(crate) fn calculate_heap_allocations() -> (usize, usize) {
        let mut total_bytes = 0;
        let mut num_allocations = 0;

        total_bytes += std::mem::size_of::<Context>();
        // Vec<Box<RefCell<CodecInstanceContainer>>> with initial capacity 2:
        // 1 allocation for the Vec pointer buffer; individual Boxes allocate on demand.
        if std::mem::size_of::<Box<RefCell<CodecInstanceContainer>>>()
            * Self::default_codecs_capacity()
            > 0
        {
            total_bytes += std::mem::size_of::<Box<RefCell<CodecInstanceContainer>>>()
                * Self::default_codecs_capacity();
            num_allocations += 1;
        }

        // Vec<i32> with capacity 2 (inside RefCell, but RefCell is inline)
        if std::mem::size_of::<i32>() * Self::default_codecs_capacity() > 0 {
            total_bytes += std::mem::size_of::<i32>() * Self::default_codecs_capacity();
            num_allocations += 1;
        }

        // DenseSlotMap in BitmapsContainer with capacity 16
        // DenseSlotMap typically uses 2 Vec allocations (one for slots, one for keys)
        let slot_size = std::mem::size_of::<RefCell<crate::graphics::bitmaps::Bitmap>>();
        let key_size = std::mem::size_of::<crate::graphics::bitmaps::BitmapKey>();
        if slot_size * crate::graphics::bitmaps::BitmapsContainer::default_capacity() > 0 {
            total_bytes +=
                slot_size * crate::graphics::bitmaps::BitmapsContainer::default_capacity();
            num_allocations += 1;
        }
        if key_size * crate::graphics::bitmaps::BitmapsContainer::default_capacity() > 0 {
            total_bytes +=
                key_size * crate::graphics::bitmaps::BitmapsContainer::default_capacity();
            num_allocations += 1;
        }

        // Arc<AtomicBool> for cancellation_token - 1 heap allocation
        total_bytes += std::mem::size_of::<AtomicBool>();
        num_allocations += 1;

        (total_bytes, num_allocations)
    }
}

#[test]
fn test_take_output_buffer_wrong_type_error() {
    // 1x1 RGBA PNG
    let png_bytes: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let mut context = Context::create().unwrap();
    context.add_input_vector(0, png_bytes).unwrap();

    assert_eq!(ErrorKind::InvalidArgument, context.take_output_buffer(0).err().unwrap().kind);
}

#[test]
fn test_get_ptr_on_decoder_returns_invalid_operation() {
    let png_bytes: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let mut context = Context::create().unwrap();
    context.add_input_vector(0, png_bytes).unwrap();

    let err = context.get_output_buffer_ptr(0).err().unwrap();
    assert_eq!(ErrorKind::InvalidArgument, err.kind);
}

#[test]
fn test_take_output_before_encode_returns_empty_vec() {
    let mut context = Context::create().unwrap();
    context.add_output_buffer(0).unwrap();

    let bytes = context.take_output_buffer(0).unwrap();
    assert!(bytes.is_empty());
}

#[test]
fn test_take_twice_returns_invalid_state() {
    let mut context = Context::create().unwrap();
    context.add_output_buffer(0).unwrap();

    let _ = context.take_output_buffer(0).unwrap();
    let err = context.take_output_buffer(0).err().unwrap();
    assert_eq!(ErrorKind::InvalidArgument, err.kind);
    assert!(err.message.contains("already been taken"));
}

#[test]
fn test_get_ptr_then_take_returns_invalid_state() {
    let mut context = Context::create().unwrap();
    context.add_output_buffer(0).unwrap();

    let (ptr, len) = context.get_output_buffer_ptr(0).unwrap();
    assert!(!ptr.is_null());

    let err = context.take_output_buffer(0).err().unwrap();
    assert_eq!(ErrorKind::InvalidArgument, err.kind);
    assert!(err.message.contains("raw pointer"));
}

#[test]
fn test_get_ptr_idempotent() {
    let mut context = Context::create().unwrap();
    context.add_output_buffer(0).unwrap();

    let (ptr1, len1) = context.get_output_buffer_ptr(0).unwrap();
    let (ptr2, len2) = context.get_output_buffer_ptr(0).unwrap();
    assert_eq!(ptr1, ptr2);
    assert_eq!(len1, len2);
}

#[test]
fn test_get_ptr_after_take_returns_invalid_state() {
    let mut context = Context::create().unwrap();
    context.add_output_buffer(0).unwrap();

    let _ = context.take_output_buffer(0).unwrap();
    let err = context.get_output_buffer_ptr(0).err().unwrap();
    assert_eq!(ErrorKind::InvalidArgument, err.kind);
    assert!(err.message.contains("already been taken"));
}

#[test]
fn test_take_on_nonexistent_io_id() {
    let mut context = Context::create().unwrap();
    let err = context.take_output_buffer(42).err().unwrap();
    assert_eq!(ErrorKind::IoIdNotFound, err.kind);
}

#[test]
fn test_take_after_encode_returns_data() {
    use imageflow_types as s;
    let png_bytes: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, png_bytes).unwrap();
    ctx.add_output_buffer(1).unwrap();

    let execute = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        job_options: None,
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id: 0, commands: None },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Libpng {
                    depth: None,
                    matte: None,
                    zlib_compression: None,
                },
            },
        ]),
    };
    ctx.execute_1(execute).unwrap();

    let bytes = ctx.take_output_buffer(1).unwrap();
    assert!(!bytes.is_empty());
    assert!(bytes.starts_with(b"\x89PNG"));
}

#[test]
fn test_get_ptr_after_encode_then_take_blocked() {
    use imageflow_types as s;
    let png_bytes: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, png_bytes).unwrap();
    ctx.add_output_buffer(1).unwrap();

    let execute = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        job_options: None,
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id: 0, commands: None },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Libpng {
                    depth: None,
                    matte: None,
                    zlib_compression: None,
                },
            },
        ]),
    };
    ctx.execute_1(execute).unwrap();

    // Lend the pointer (C ABI path)
    let (ptr, len) = ctx.get_output_buffer_ptr(1).unwrap();
    assert!(!ptr.is_null());
    assert!(len > 0);

    // take should be blocked
    let err = ctx.take_output_buffer(1).err().unwrap();
    assert_eq!(ErrorKind::InvalidArgument, err.kind);
    assert!(err.message.contains("raw pointer"));

    // get_ptr again should be idempotent
    let (ptr2, len2) = ctx.get_output_buffer_ptr(1).unwrap();
    assert_eq!(ptr, ptr2);
    assert_eq!(len, len2);
}

impl Drop for Context {
    /// Used by abi; should not panic
    fn drop(&mut self) {
        self.codecs.clear();
    }
}

#[test]
fn test_context_size() {
    eprintln!("std::mem::sizeof(Context) = {}", std::mem::size_of::<Context>());
    assert!(std::mem::size_of::<Context>() < 400);
}

#[test]
fn test_thread_safe_context_size() {
    println!("std::mem::sizeof(ThreadSafeContext) = {}", std::mem::size_of::<ThreadSafeContext>());
    eprintln!("std::mem::sizeof(ThreadSafeContext) = {}", std::mem::size_of::<ThreadSafeContext>());
    assert!(std::mem::size_of::<ThreadSafeContext>() <= 560);
}

#[test]
fn test_calculate_context_heap_size() {
    let (context_bytes, context_allocs) = Context::calculate_heap_allocations();
    let (thread_safe_bytes, thread_safe_allocs) = ThreadSafeContext::calculate_heap_allocations();

    eprintln!(
        "Context::calculate_heap_allocations() = ({} bytes, {} allocations)",
        context_bytes, context_allocs
    );
    eprintln!(
        "ThreadSafeContext::calculate_heap_allocations() = ({} bytes, {} allocations)",
        thread_safe_bytes, thread_safe_allocs
    );

    // ThreadSafeContext and Context share the same heap allocations (Context is inside RwLock)
    assert!(thread_safe_bytes > context_bytes);
    assert!(thread_safe_allocs >= context_allocs);

    // Sanity check: should have some allocations
    assert!(context_allocs > 0);
    assert!(context_bytes > 0);

    // Fail if this grows so we can notice it
    // Windows has larger RwLock/Mutex, so allow a few extra bytes
    assert!(context_allocs <= 6);
    assert!(context_bytes <= 1056);

    assert!(context_allocs <= 6);
    assert!(thread_safe_bytes <= 1248);
}

#[test]
fn test_cancellation_token_implements_stop() {
    let token = CancellationToken::new();

    // Before cancellation: check() returns Ok, should_stop() returns false
    assert_eq!(token.check(), Ok(()));
    assert!(!token.should_stop());

    // After cancellation: check() returns Err(Cancelled), should_stop() returns true
    token.cancel_internal();
    assert_eq!(token.check(), Err(StopReason::Cancelled));
    assert!(token.should_stop());
}

#[cfg(debug_assertions)]
#[test]
fn test_cancellation_token_stop_with_poll_countdown() {
    let token = CancellationToken::new();

    // fetch_sub returns the *previous* value, so countdown=2 means:
    // poll 1: prev=2, now=1, 2 >= 1 → Ok
    // poll 2: prev=1, now=0, 1 >= 1 → Ok
    // poll 3: prev=0, now=-1, 0 < 1 → Cancelled
    token.request_cancellation_after_n_polls(2);

    assert_eq!(token.check(), Ok(()));
    assert_eq!(token.check(), Ok(()));
    assert_eq!(token.check(), Err(StopReason::Cancelled));
    assert!(token.should_stop());
}

#[test]
fn test_default_context_denies_filename_io_and_rejects_job_widening() {
    use imageflow_types as s;

    let mut ctx = Context::create().unwrap();
    assert_eq!(Some(false), ctx.security.allow_io_filename);

    // configure_security is monotonic-deny: it must not widen Some(false) -> Some(true).
    let mut widen = s::ExecutionSecurity::unspecified();
    widen.allow_io_filename = Some(true);
    ctx.configure_security(widen.clone());
    assert_eq!(Some(false), ctx.security.allow_io_filename);

    // A JSON job attempting to widen allow_io_filename must fail with InvalidArgument.
    let build = s::Build001 {
        builder_config: Some(s::Build001Config {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: Some(widen),
            job_options: None,
        }),
        io: vec![],
        framewise: s::Framewise::Steps(vec![]),
    };
    let err = ctx.build_1(build).expect_err("widening allow_io_filename must be rejected");
    assert_eq!(ErrorKind::InvalidArgument, err.kind);
    assert_eq!(Some(false), ctx.security.allow_io_filename);
}

#[test]
fn test_trusted_filename_io_opt_in_can_be_narrowed_monotonically() {
    use imageflow_types as s;

    let mut ctx = Context::create().unwrap();
    ctx.set_allow_io_filename(true);
    assert_eq!(Some(true), ctx.security.allow_io_filename);

    // Inline job security narrowing to Some(false) denies Filename IO for that
    // job without leaking onto Context.security for subsequent jobs.
    let mut narrow = s::ExecutionSecurity::unspecified();
    narrow.allow_io_filename = Some(false);
    let denied_build = s::Build001 {
        builder_config: Some(s::Build001Config {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: Some(narrow.clone()),
            job_options: None,
        }),
        io: vec![s::IoEnum::Filename("/nonexistent/should_be_denied.png".to_owned()).into_input(0)],
        framewise: s::Framewise::Steps(vec![]),
    };
    let err = ctx
        .build_1(denied_build)
        .expect_err("inline allow_io_filename=false must deny Filename IO for that job");
    assert_eq!(ErrorKind::InvalidArgument, err.kind);
    assert!(err.message.contains("allow_io_filename"), "unexpected error: {}", err.message);
    assert_eq!(
        Some(true),
        ctx.current_security().allow_io_filename,
        "inline job narrowing must not leak across jobs on the same Context"
    );

    // Context-level narrowing via set_trusted_policy / configure_security persists
    // monotonically, and subsequent jobs trying to widen are rejected.
    ctx.set_trusted_policy(narrow).unwrap();
    assert_eq!(Some(false), ctx.current_security().allow_io_filename);

    let mut widen = s::ExecutionSecurity::unspecified();
    widen.allow_io_filename = Some(true);
    let exec2 = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: Some(widen),
        job_options: None,
        framewise: s::Framewise::Steps(vec![]),
    };
    let err = ctx.execute_1(exec2).expect_err("subsequent widen must be rejected");
    assert_eq!(ErrorKind::InvalidArgument, err.kind);
    assert_eq!(Some(false), ctx.current_security().allow_io_filename);
}

#[test]
fn test_inline_job_security_does_not_leak_across_jobs() {
    use imageflow_types as s;

    let mut ctx = Context::create().unwrap();
    let orig_decode = ctx.current_security().max_decode_size;
    let orig_input = ctx.current_security().max_input_file_bytes;
    let orig_threads = ctx.current_security().max_threads;

    let mut tight = s::ExecutionSecurity::unspecified();
    tight.max_decode_size = Some(s::FrameSizeLimit { w: 16, h: 16, megapixels: 0.001 });
    tight.max_input_file_bytes = Some(128);
    tight.max_threads = Some(1);

    let exec = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: Some(tight),
        job_options: None,
        framewise: s::Framewise::Steps(vec![]),
    };
    let _ = ctx.execute_1(exec);

    assert_eq!(ctx.current_security().max_decode_size, orig_decode);
    assert_eq!(ctx.current_security().max_input_file_bytes, orig_input);
    assert_eq!(ctx.current_security().max_threads, orig_threads);

    // Without a trusted policy, inline scalar limits can raise sane_defaults()
    // for a single job (preserving ABI 3.0-3.2 behavior), without leaking to
    // subsequent jobs and without allowing `allow_io_filename` widening.
    let mut wide = s::ExecutionSecurity::unspecified();
    wide.max_frame_size = Some(s::FrameSizeLimit { w: 12_000, h: 12_000, megapixels: 200.0 });
    let eff = ctx.compute_effective_job_security(wide.clone()).unwrap();
    assert_eq!(eff.max_frame_size.unwrap().w, 12_000);
    assert_eq!(ctx.current_security().max_frame_size.unwrap().w, 10_000);

    // Once a trusted policy is installed, the same inline widening is clamped.
    ctx.set_trusted_policy(s::ExecutionSecurity::sane_defaults()).unwrap();
    let clamped = ctx.compute_effective_job_security(wide).unwrap();
    assert_eq!(clamped.max_frame_size.unwrap().w, 10_000);

    // Catching a panic inside `with_job_security` must still restore state via Drop.
    let mut panic_sec = s::ExecutionSecurity::unspecified();
    panic_sec.max_input_file_bytes = Some(42);
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = ctx.with_job_security::<()>(Some(panic_sec), |inner| {
            assert_eq!(inner.current_security().max_input_file_bytes, Some(42));
            panic!("simulated panic inside job");
        });
    }));
    assert!(caught.is_err());
    assert_eq!(ctx.current_security().max_input_file_bytes, orig_input);
}

#[cfg(feature = "bmp")]
#[test]
fn test_still_image_redecode_does_not_accumulate_total_file_pixels_across_jobs() {
    use imageflow_types as s;

    // 4x4 24-bit BMP (16 px) decoded twice on the same cached io_id via
    // `ZenDecoder`'s single-frame path with max_total_file_pixels = 24
    // (1.5x one frame): both jobs must succeed without accumulating
    // still-image pixels across jobs.
    let mut bmp_4x4 = Vec::with_capacity(14 + 40 + 48);
    bmp_4x4.extend_from_slice(b"BM");
    bmp_4x4.extend_from_slice(&(102u32).to_le_bytes()); // file size
    bmp_4x4.extend_from_slice(&0u32.to_le_bytes()); // reserved
    bmp_4x4.extend_from_slice(&(54u32).to_le_bytes()); // pixel offset
    bmp_4x4.extend_from_slice(&(40u32).to_le_bytes()); // BITMAPINFOHEADER
    bmp_4x4.extend_from_slice(&(4i32).to_le_bytes()); // width = 4
    bmp_4x4.extend_from_slice(&(4i32).to_le_bytes()); // height = 4
    bmp_4x4.extend_from_slice(&(1u16).to_le_bytes()); // planes
    bmp_4x4.extend_from_slice(&(24u16).to_le_bytes()); // bpp = 24
    bmp_4x4.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    bmp_4x4.extend_from_slice(&(48u32).to_le_bytes()); // image size (4 rows * 12 B)
    bmp_4x4.extend_from_slice(&[0u8; 16]); // ppm + colors
    bmp_4x4.extend_from_slice(&[0xFFu8; 48]); // 4x4 white BGR pixels

    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, bmp_4x4).unwrap();
    ctx.add_output_buffer(1).unwrap();
    ctx.add_output_buffer(2).unwrap();

    let mut limit_24 = s::ExecutionSecurity::unspecified();
    limit_24.max_total_file_pixels = Some(24);
    for out_id in [1, 2] {
        ctx.execute_1(s::Execute001 {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: Some(limit_24.clone()),
            job_options: None,
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Encode {
                    io_id: out_id,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
                },
            ]),
        })
        .unwrap_or_else(|e| panic!("re-decode into out_id={out_id} should succeed: {e}"));
    }
}

#[test]
fn test_trusted_policy_cannot_be_widened_and_rejects_invalid_scalars() {
    use imageflow_types as s;

    let mut ctx = Context::create().unwrap();
    let mut trusted = s::ExecutionSecurity::unspecified();
    trusted.max_decode_size = Some(s::FrameSizeLimit { w: 100, h: 200, megapixels: 0.5 });
    trusted.max_input_file_bytes = Some(4096);
    trusted.max_threads = Some(2);
    ctx.set_trusted_policy(trusted).unwrap();

    // Attempting to widen scalars via inline security is clamped to min(trusted, inline).
    let mut wide = s::ExecutionSecurity::unspecified();
    wide.max_decode_size = Some(s::FrameSizeLimit { w: 5000, h: 50, megapixels: 10.0 });
    wide.max_input_file_bytes = Some(1_000_000);
    wide.max_threads = Some(16);
    let eff = ctx.compute_effective_job_security(wide).unwrap();
    assert_eq!(eff.max_decode_size, Some(s::FrameSizeLimit { w: 100, h: 50, megapixels: 0.5 }));
    assert_eq!(eff.max_input_file_bytes, Some(4096));
    assert_eq!(eff.max_threads, Some(2));

    // NaN / negative megapixels and max_threads = 0 are rejected.
    let mut nan_sec = s::ExecutionSecurity::unspecified();
    nan_sec.max_decode_size = Some(s::FrameSizeLimit { w: 100, h: 100, megapixels: f32::NAN });
    assert_eq!(
        ctx.compute_effective_job_security(nan_sec).unwrap_err().kind,
        ErrorKind::InvalidArgument
    );

    let mut zero_threads = s::ExecutionSecurity::unspecified();
    zero_threads.max_threads = Some(0);
    assert_eq!(
        ctx.compute_effective_job_security(zero_threads).unwrap_err().kind,
        ErrorKind::InvalidArgument
    );
}

#[test]
fn test_lazy_decoder_defers_sniffing_until_execute_with_job_security() {
    use imageflow_types as s;

    // 1. Unknown/garbage bytes succeed at add_copied_input_buffer and fail only
    //    when decoded or probed.
    let mut ctx = Context::create().unwrap();
    ctx.add_copied_input_buffer(0, b"NOT AN IMAGE AT ALL")
        .expect("add_copied_input_buffer must stay lazy and not sniff or run decoders eagerly");
    let err = ctx
        .get_unscaled_rotated_image_info(0)
        .expect_err("probing garbage input must fail with NoEnabledDecoderFound");
    assert_eq!(err.kind, ErrorKind::NoEnabledDecoderFound);

    // 2. Inline Execute001.security.max_input_file_bytes applies to an input
    //    already added via add_copied_input_buffer, and does not leak to the
    //    next job on the same Context.
    let png_bytes: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let mut ctx2 = Context::create().unwrap();
    ctx2.add_copied_input_buffer(0, &png_bytes).unwrap();
    ctx2.add_output_buffer(1).unwrap();

    let mut tiny_limit = s::ExecutionSecurity::unspecified();
    tiny_limit.max_input_file_bytes = Some(10);
    let denied = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: Some(tiny_limit),
        job_options: None,
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id: 0, commands: None },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
            },
        ]),
    };
    let err = ctx2
        .execute_1(denied)
        .expect_err("inline max_input_file_bytes must reject oversized already-added buffer");
    assert_eq!(err.kind, ErrorKind::SizeLimitExceeded);

    // Subsequent job on the same Context without the tiny inline cap succeeds,
    // proving DecoderPlaceholder(io) was restored cleanly and inline security
    // did not leak.
    let ok_job = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        job_options: None,
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id: 0, commands: None },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
            },
        ]),
    };
    ctx2.execute_1(ok_job).expect("subsequent job without tiny cap must succeed");
    assert!(ctx2.take_output_buffer(1).unwrap().starts_with(b"\x89PNG"));

    // 3. Even after get_image_info eagerly initializes the decoder under
    //    default security, a subsequent execute_1 with tighter inline
    //    max_input_file_bytes still enforces the job cap on ZenDecoder and
    //    does not leak onto later jobs.
    #[cfg(feature = "zen-codecs")]
    {
        let mut ctx3 = Context::create().unwrap();
        ctx3.add_copied_input_buffer(0, &png_bytes).unwrap();
        ctx3.add_output_buffer(1).unwrap();
        let info = ctx3.get_unscaled_rotated_image_info(0).unwrap();
        assert_eq!((info.image_width, info.image_height), (1, 1));

        let mut tighter = s::ExecutionSecurity::unspecified();
        tighter.max_input_file_bytes = Some(10);
        let denied2 = s::Execute001 {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: Some(tighter),
            job_options: None,
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
                },
            ]),
        };
        let err = ctx3
            .execute_1(denied2)
            .expect_err("tighter inline max_input_file_bytes must apply even after probe");
        assert_eq!(err.kind, ErrorKind::SizeLimitExceeded);

        let ok2 = s::Execute001 {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: None,
            job_options: None,
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
                },
            ]),
        };
        ctx3.execute_1(ok2).expect("subsequent job without tighter cap must succeed");
        assert!(ctx3.take_output_buffer(1).unwrap().starts_with(b"\x89PNG"));
    }
}

#[test]
fn test_encoder_lent_pointer_stability_across_codec_growth() {
    use imageflow_types as s;

    // Minimal 1x1 GIF89a (35 bytes), also exercises CodecContainer + ZenGifDecoder under Miri.
    let gif_bytes: Vec<u8> = vec![
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xFF, 0xFF, 0xFF, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02,
        0x02, 0x44, 0x01, 0x00, 0x3B,
    ];

    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, gif_bytes.clone()).unwrap();
    ctx.add_output_buffer(1).unwrap();

    let execute = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        job_options: None,
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id: 0, commands: None },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
            },
        ]),
    };
    ctx.execute_1(execute).unwrap();

    // Lend pointer to output 1.
    let (ptr1, len1) = ctx.get_output_buffer_ptr(1).unwrap();
    assert!(!ptr1.is_null());
    assert!(len1 > 8);

    // Grow `ctx.codecs` far past initial capacity (2) to force multiple
    // backing Vec reallocations in CodecContainer while pointer 1 is lent.
    for id in 10..35 {
        ctx.add_output_buffer(id).unwrap();
    }
    ctx.add_input_vector(2, gif_bytes.clone()).unwrap();
    ctx.add_input_vector(3, gif_bytes).unwrap();

    // Run another encode job into a different output slot while slot 1 stays lent.
    let execute2 = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        job_options: None,
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id: 2, commands: None },
            s::Node::Encode {
                io_id: 10,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
            },
        ]),
    };
    ctx.execute_1(execute2).unwrap();
    assert!(ctx.take_output_buffer(10).unwrap().starts_with(b"\x89PNG"));

    // Taking lent slot 1 or encoding into it again must fail cleanly without invalidating ptr1.
    assert_eq!(ctx.take_output_buffer(1).err().unwrap().kind, ErrorKind::InvalidArgument);
    let write_to_lent = s::Execute001 {
        graph_recording: Some(s::Build001GraphRecording::off()),
        security: None,
        job_options: None,
        framewise: s::Framewise::Steps(vec![
            s::Node::Decode { io_id: 3, commands: None },
            s::Node::Encode {
                io_id: 1,
                preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
            },
        ]),
    };
    let err = ctx.execute_1(write_to_lent).err().unwrap();
    assert_eq!(err.kind, ErrorKind::InvalidState);
    assert!(err.message.contains("already been finalized"), "unexpected error: {}", err.message);

    // Re-querying output 1 pointer must return the exact same address and length.
    let (ptr2, len2) = ctx.get_output_buffer_ptr(1).unwrap();
    assert_eq!((ptr2, len2), (ptr1, len1));
}

#[cfg(feature = "gif")]
#[test]
fn test_max_total_file_pixels_enforced_across_animated_gif_frames() {
    use imageflow_types as s;

    // Minimal valid 3-frame 4x4 GIF89a (16 px per frame, 48 cumulative pixels).
    let mut gif = Vec::new();
    gif.extend_from_slice(b"GIF89a");
    gif.extend_from_slice(&4u16.to_le_bytes()); // width = 4
    gif.extend_from_slice(&4u16.to_le_bytes()); // height = 4
    gif.push(0x80); // GCT present, 2 entries
    gif.push(0x00); // bg color index
    gif.push(0x00); // pixel aspect
    gif.extend_from_slice(&[0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF]); // 2-entry GCT
    for _ in 0..3 {
        // Graphic Control Extension (100 ms delay)
        gif.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00, 0x0A, 0x00, 0x00, 0x00]);
        // Image Descriptor (1x1 sub-frame at 0,0 on the 4x4 canvas; each
        // composited output frame is 4x4 = 16 pixels)
        gif.push(0x2C);
        gif.extend_from_slice(&0u16.to_le_bytes());
        gif.extend_from_slice(&0u16.to_le_bytes());
        gif.extend_from_slice(&1u16.to_le_bytes());
        gif.extend_from_slice(&1u16.to_le_bytes());
        gif.push(0x00);
        gif.extend_from_slice(&[0x02, 0x02, 0x44, 0x01, 0x00]);
    }
    gif.push(0x3B);

    // 1. Cap at 32 pixels (2 frames) must reject the 3-frame (48 px) animation.
    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, gif.clone()).unwrap();
    ctx.add_output_buffer(1).unwrap();
    let mut tight = s::ExecutionSecurity::unspecified();
    tight.max_total_file_pixels = Some(32);
    let err = ctx
        .execute_1(s::Execute001 {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: Some(tight),
            job_options: None,
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Encode { io_id: 1, preset: s::EncoderPreset::Gif },
            ]),
        })
        .expect_err("3-frame 4x4 GIF (48 px) must fail under max_total_file_pixels=32");
    assert_eq!(err.kind, ErrorKind::SizeLimitExceeded);

    // 2. Cap at exact boundary (48 pixels) must succeed.
    let mut ctx_ok = Context::create().unwrap();
    ctx_ok.add_input_vector(0, gif.clone()).unwrap();
    ctx_ok.add_output_buffer(1).unwrap();
    let mut exact = s::ExecutionSecurity::unspecified();
    exact.max_total_file_pixels = Some(48);
    ctx_ok
        .execute_1(s::Execute001 {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: Some(exact),
            job_options: None,
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode { io_id: 0, commands: None },
                s::Node::Encode { io_id: 1, preset: s::EncoderPreset::Gif },
            ]),
        })
        .expect("3-frame 4x4 GIF (48 px) must succeed at exact max_total_file_pixels=48");
    assert!(ctx_ok.take_output_buffer(1).unwrap().starts_with(b"GIF8"));

    // 3. Single-frame SelectFrame(0) with cap = 16 pixels must succeed.
    let mut ctx_one = Context::create().unwrap();
    ctx_one.add_input_vector(0, gif).unwrap();
    ctx_one.add_output_buffer(1).unwrap();
    let mut one_frame = s::ExecutionSecurity::unspecified();
    one_frame.max_total_file_pixels = Some(16);
    ctx_one
        .execute_1(s::Execute001 {
            graph_recording: Some(s::Build001GraphRecording::off()),
            security: Some(one_frame),
            job_options: None,
            framewise: s::Framewise::Steps(vec![
                s::Node::Decode {
                    io_id: 0,
                    commands: Some(vec![s::DecoderCommand::SelectFrame(0)]),
                },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: None },
                },
            ]),
        })
        .expect("SelectFrame(0) on 4x4 GIF must succeed under max_total_file_pixels=16");
    assert!(ctx_one.take_output_buffer(1).unwrap().starts_with(b"\x89PNG"));
}

#[test]
fn test_cancelled_context_rejected_on_probe_get_image_info() {
    let png_bytes: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    // 1. Pre-cancelled before lazy decoder init (`ensure_decoder` gate).
    let mut ctx = Context::create().unwrap();
    ctx.add_input_vector(0, png_bytes.clone()).unwrap();
    ctx.cancellation_token.cancel_internal();
    let err = ctx
        .get_unscaled_rotated_image_info(0)
        .expect_err("cancelled context must fail on get_image_info probe");
    assert_eq!(err.kind, ErrorKind::OperationCancelled);

    // 2. Cancelled after decoder instantiation (`ensure_info_probed` gate).
    let mut ctx2 = Context::create().unwrap();
    ctx2.add_input_vector(0, png_bytes).unwrap();
    let info = ctx2.get_unscaled_rotated_image_info(0).unwrap();
    assert_eq!((info.image_width, info.image_height), (1, 1));
    ctx2.cancellation_token.cancel_internal();
    let err2 = ctx2
        .get_unscaled_rotated_image_info(0)
        .expect_err("cancelled context must also fail on repeated probe");
    assert_eq!(err2.kind, ErrorKind::OperationCancelled);
}

#[test]
fn test_configure_security_tightens_existing_trusted_policy_and_enforces_max_json_bytes() {
    use imageflow_types as s;

    let mut ctx = Context::create().unwrap();
    ctx.set_allow_io_filename(true);
    let mut trusted = s::ExecutionSecurity::unspecified();
    trusted.max_input_file_bytes = Some(1024);
    trusted.max_json_bytes = Some(1024);
    ctx.set_trusted_policy(trusted).unwrap();

    // Subsequent configure_security must monotonically tighten trusted_policy
    // instead of being shadowed by it, and must never widen allow_io_filename.
    let mut tighten = s::ExecutionSecurity::unspecified();
    tighten.max_input_file_bytes = Some(64);
    tighten.max_json_bytes = Some(16);
    tighten.allow_io_filename = Some(false);
    ctx.configure_security(tighten);

    assert_eq!(ctx.current_security().max_input_file_bytes, Some(64));
    assert_eq!(ctx.current_security().max_json_bytes, Some(16));
    assert_eq!(ctx.current_security().allow_io_filename, Some(false));

    // Tightened max_json_bytes applies to static and empty-request routes too.
    let big_empty = b"{                  }"; // 20 bytes > 16
    for endpoint in ["v1/capabilities", "v1/context/capabilities", "v1/schema/formats/v1/decodable"]
    {
        let (_resp, res) = ctx.message(endpoint, big_empty);
        assert!(res.is_err(), "{endpoint} must enforce max_json_bytes");
    }
    let (_resp, ok) = ctx.message("v1/capabilities", b"{}");
    assert!(ok.is_ok());
}
