use crate::context::Context;
use crate::flow::definitions::FrameEstimate;
use crate::json::JsonResponse;
use imageflow_riapi::sizing::LayoutError;
use std;
use std::any::Any;
use std::borrow::Cow;
use std::cmp;
use std::ffi::CStr;
use std::fmt;
use std::io;
use std::io::Write;
use std::ptr;

#[test]
fn test_file_macro_for_this_build() {
    assert!(file!().starts_with(env!("CARGO_PKG_NAME")))
}

///
/// For use when adding a call frame to an error.
/// Expands to `::CodeLocation::new(file!(), line!(), column!())`
///
#[macro_export]
macro_rules! here {
    () => {
        $crate::CodeLocation::new(file!(), line!(), column!())
    };
}

/// Creates a string literal containing the file, line, and column, with an optional message line prepended.
/// Example `loc!("hi!")` might resolve to `hi! at\nimageflow_core/src/errors.rs:32:20` with `crate build --package imageflow_core`
/// or `hi! at\n src/errors.rs:32:20` if built from the crate directory instead of the workspace.
///
#[macro_export]
macro_rules! loc {
    () => {
        concat!(file!(), ":", line!(), ":", column!())
    };
    ($msg:expr) => {
        concat!($msg, " at\n", file!(), ":", line!(), ":", column!())
    };
}

///
/// Creates a FlowError struct with the given ErrorKind and optional message format string/args.
/// Zero-allocation unless there is a message (which requires a String allocation)
/// Adds the current file:line:col to the manual call stack
///
#[macro_export]
macro_rules! nerror {
    ($kind:expr) => (
        $crate::FlowError::without_location($kind, String::new()).track()
    );
    ($kind:expr, $fmt:expr) => (
        $crate::FlowError::without_location(
            $kind,
            format!(concat!("{:?}: ", $fmt), $kind),
        )
        .track()
    );
    ($kind:expr, $fmt:expr, $($arg:tt)*) => (
        $crate::FlowError::without_location(
            $kind,
            format!(concat!("{:?}: ", $fmt), $kind, $($arg)*),
        )
        .track()
    );
}

/// Creates a FlowError of  ::ErrorKind::MethodNotImplemented with an optional message string
#[macro_export]
macro_rules! unimpl {
    () => {
        $crate::FlowError::without_location($crate::ErrorKind::MethodNotImplemented, String::new())
            .track()
    };
    ($fmt:expr) => {
        $crate::FlowError::without_location(
            $crate::ErrorKind::MethodNotImplemented,
            format!(concat!("{:?}: ", $fmt), $crate::ErrorKind::MethodNotImplemented),
        )
        .track()
    };
}

/// Creates a FlowError of  ::ErrorKind::OperationCancelled with an optional message string
#[macro_export]
macro_rules! cancelled {
    () => {
        $crate::FlowError::without_location($crate::ErrorKind::OperationCancelled, String::new())
            .track()
    };
    ($fmt:expr) => {
        $crate::FlowError::without_location(
            $crate::ErrorKind::OperationCancelled,
            format!(concat!("{:?}: ", $fmt), $crate::ErrorKind::OperationCancelled),
        )
        .track()
    };
}

/// Checks cooperative cancellation or wall-clock timeout on `$context` and
/// returns the corresponding `FlowError` (`OperationCancelled` or `OperationTimedOut`).
#[macro_export]
macro_rules! return_if_cancelled {
    ($context:expr) => {{
        if let Err(reason) = $context.stop().check() {
            return Err($crate::FlowError::from(reason).track());
        }
    }};
}

/// Create an AllocationFailed FlowError with the current stack location.
#[macro_export]
macro_rules! err_oom {
    () => {
        $crate::FlowError::without_location($crate::ErrorKind::AllocationFailed, String::new())
            .track()
    };
}

pub type Result<T> = std::result::Result<T, FlowError>;

/// A wide range of error types can be used, but we need to be able to get the category
pub trait CategorizedError {
    fn category(&self) -> ErrorCategory;
}

/// The internal error kind. Used only by Rust code (and within strings)
/// ErrorCategory is the externally provided enumeration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorKind {
    InternalError,
    AllocationFailed,
    GifDecodingError,
    GifEncodingError,
    ImageDecodingError,
    ImageEncodingError,
    JpegDecodingError,
    QuantizationError,
    LodePngEncodingError,
    MozjpegEncodingError,
    CodecDisabledError,
    NoEnabledDecoderFound,
    DecodingIoError,
    ColorProfileError,
    EncodingIoError,
    VisualizerIoError,
    GraphCyclic,
    InvalidNodeConnections,
    LayoutError,
    DuplicateIoId,
    GraphInvalid,
    NullArgument,
    InvalidArgument,
    InvalidCoordinates,
    InvalidNodeParams,
    InvalidMessageEndpoint,
    IoIdNotFound,
    BitmapKeyNotFound,
    ItemNotFound,
    FailedBorrow, // Still borrowed somewhere else
    NodeParamsMismatch,
    BitmapPointerNull,
    MethodNotImplemented,
    ValidationNotImplemented,
    InvalidOperation,
    InvalidState,
    FetchError,
    SizeLimitExceeded,
    InvalidBitmapType,
    OperationCancelled,
    OperationTimedOut,
    Category(ErrorCategory),
}
impl CategorizedError for ErrorKind {
    fn category(&self) -> ErrorCategory {
        match *self {
            ErrorKind::AllocationFailed => ErrorCategory::OutOfMemory,

            ErrorKind::GraphInvalid
            | ErrorKind::GraphCyclic
            | ErrorKind::InvalidNodeConnections => ErrorCategory::GraphInvalid,
            ErrorKind::NullArgument
            | ErrorKind::InvalidArgument
            | ErrorKind::InvalidCoordinates
            | ErrorKind::InvalidMessageEndpoint
            | ErrorKind::IoIdNotFound
            | ErrorKind::ItemNotFound
            | ErrorKind::DuplicateIoId
            | ErrorKind::LayoutError
            | ErrorKind::CodecDisabledError
            | ErrorKind::SizeLimitExceeded
            | ErrorKind::InvalidNodeParams => ErrorCategory::ArgumentInvalid,

            ErrorKind::FailedBorrow
            | ErrorKind::NodeParamsMismatch
            | ErrorKind::BitmapPointerNull
            | ErrorKind::MethodNotImplemented
            | ErrorKind::ValidationNotImplemented
            | ErrorKind::InvalidOperation
            | ErrorKind::InternalError
            | ErrorKind::InvalidState
            | ErrorKind::QuantizationError
            | ErrorKind::LodePngEncodingError
            | ErrorKind::MozjpegEncodingError
            | ErrorKind::ImageEncodingError
            | ErrorKind::BitmapKeyNotFound
            | ErrorKind::VisualizerIoError
            | ErrorKind::InvalidBitmapType
            | ErrorKind::GifEncodingError => ErrorCategory::InternalError,
            ErrorKind::GifDecodingError
            | ErrorKind::JpegDecodingError
            | ErrorKind::NoEnabledDecoderFound
            | ErrorKind::ImageDecodingError
            | ErrorKind::ColorProfileError => ErrorCategory::ImageMalformed,
            ErrorKind::FetchError | ErrorKind::DecodingIoError | ErrorKind::EncodingIoError => {
                ErrorCategory::IoError
            }
            ErrorKind::OperationCancelled => ErrorCategory::OperationCancelled,
            ErrorKind::OperationTimedOut => ErrorCategory::OperationTimedOut,
            ErrorKind::Category(c) => c,
        }
    }
}
impl ErrorKind {
    pub fn cat(&self) -> ErrorCategory {
        self.category()
    }
    pub fn is_oom(&self) -> bool {
        self.category() == ErrorCategory::OutOfMemory
    }
}

/// We manually record stack locations when an error occurs. Each takes 32 bytes.
/// We need the ability to debug production, and there are
/// few other options. &'static str *is* expensive at 24 bytes,
/// but interning adds complexity. We would need lockless interning.
#[derive(Debug, Copy, Clone, Default, PartialEq)]
pub struct CodeLocation {
    file: &'static str,
    line: u32,
    column: u32,
}
impl CodeLocation {
    pub fn new(file: &'static str, line: u32, column: u32) -> CodeLocation {
        CodeLocation { file, line, column }
    }
    pub fn col(&self) -> u32 {
        self.column
    }
    pub fn line(&self) -> u32 {
        self.line
    }
    pub fn file(&self) -> &'static str {
        self.file
    }
}

/// The most widely-used error type. Preferred for its ability to store stack locations,
/// map to ErrorCategories easily, and include structured information about the problematic
/// operation node. Backed natively by `whereat::AtTraceBoxed` (8 bytes inline), keeping
/// `size_of::<FlowError>() <= 64` bytes and allocation-free unless (a) a message is used,
/// (b) a stack location is recorded, or (c) structured details are attached.
/// No allocations ever occur if `ErrorKind::AllocationFailed`.
pub struct FlowError {
    pub kind: ErrorKind,
    pub message: String,
    trace: ::whereat::AtTraceBoxed,
    pub node: Option<Box<crate::flow::definitions::NodeDebugInfo>>,
    pub details: Option<Box<imageflow_types::json_messages::ErrorDetails>>,
}

impl PartialEq for FlowError {
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.message == other.message
            && self.node == other.node
            && self.details == other.details
    }
}

impl Clone for FlowError {
    fn clone(&self) -> Self {
        let mut trace = ::whereat::AtTraceBoxed::new();
        if !self.kind.is_oom()
            && let Some(src) = self.trace.as_ref()
        {
            let dst = trace.get_or_insert_mut();
            if let Some(info) = src.crate_info() {
                dst.set_crate_info(info);
            }
            for frame in src.frames() {
                dst.push(::whereat::AtFrameOwned::new(frame.location()));
            }
        }
        FlowError {
            kind: self.kind.clone(),
            message: self.message.clone(),
            trace,
            node: self.node.clone(),
            details: self.details.clone(),
        }
    }
}

impl ::whereat::AtTraceable for FlowError {
    fn trace_mut(&mut self) -> &mut ::whereat::AtTrace {
        let t = self.trace.get_or_insert_mut();
        if t.crate_info().is_none() {
            t.set_crate_info(crate::at_crate_info());
        }
        t
    }

    fn trace(&self) -> Option<&::whereat::AtTrace> {
        self.trace.as_ref()
    }

    fn fmt_message(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            write!(f, "{:?}", self.kind)
        } else {
            f.write_str(&self.message)
        }
    }
}

impl From<::imageflow_helpers::colors::ParseColorError> for FlowError {
    fn from(f: ::imageflow_helpers::colors::ParseColorError) -> Self {
        match f {
            ::imageflow_helpers::colors::ParseColorError::ColorNotRecognized(e) => {
                FlowError::without_location(
                    ErrorKind::InvalidArgument,
                    format!("Color Not Recognized: {:?}", e),
                )
            }
            ::imageflow_helpers::colors::ParseColorError::FormatIncorrect(e) => {
                FlowError::without_location(
                    ErrorKind::InvalidArgument,
                    format!("Color Format Incorrect: {:?}", e),
                )
            }
            ::imageflow_helpers::colors::ParseColorError::NotHexadecimal { desc, parse_error } => {
                FlowError::without_location(
                    ErrorKind::InvalidArgument,
                    format!("Color Not Hexadecimal: {:?} {:?}", desc, parse_error),
                )
            }
        }
    }
}

impl From<enough::StopReason> for FlowError {
    fn from(reason: enough::StopReason) -> Self {
        match reason {
            enough::StopReason::Cancelled => {
                FlowError::without_location(ErrorKind::OperationCancelled, String::new())
            }
            enough::StopReason::TimedOut => FlowError::without_location(
                ErrorKind::OperationTimedOut,
                "Operation timed out".to_string(),
            ),
            _ => FlowError::without_location(
                // StopReason is #[non_exhaustive]
                ErrorKind::OperationCancelled,
                format!("Operation stopped: {}", reason),
            ),
        }
    }
}

impl FlowError {
    pub fn from_visualizer(e: ::std::io::Error) -> Self {
        FlowError::without_location(ErrorKind::VisualizerIoError, format!("{:?}", e))
    }

    pub fn from_encoder(e: ::std::io::Error) -> Self {
        if e.kind() == ::std::io::ErrorKind::InvalidInput {
            FlowError::without_location(ErrorKind::InternalError, format!("{:?}", e))
        } else {
            FlowError::without_location(ErrorKind::EncodingIoError, format!("{:?}", e))
        }
    }

    pub fn with_details(mut self, details: imageflow_types::json_messages::ErrorDetails) -> Self {
        if !self.kind.is_oom() {
            self.details = Some(Box::new(details));
        }
        self
    }

    pub fn with_reason(self, reason: impl Into<String>) -> Self {
        let mut d = self.to_error_details();
        d.reason = Some(reason.into());
        self.with_details(d)
    }

    pub fn to_error_details(&self) -> imageflow_types::json_messages::ErrorDetails {
        if let Some(ref details) = self.details {
            return (**details).clone();
        }
        let mut details = imageflow_types::json_messages::ErrorDetails::new(
            self.category().to_imageflow_category_code(),
        );
        details.reason = match self.kind {
            ErrorKind::OperationTimedOut => Some("timed_out".to_owned()),
            ErrorKind::OperationCancelled => Some("cancelled".to_owned()),
            ErrorKind::CodecDisabledError => Some("codec_denied".to_owned()),
            _ => None,
        };
        details
    }
    pub fn from_decoder(e: ::std::io::Error) -> Self {
        if e.kind() == ::std::io::ErrorKind::InvalidInput {
            FlowError::without_location(ErrorKind::InternalError, format!("{:?}", e))
        } else {
            FlowError::without_location(ErrorKind::DecodingIoError, format!("{:?}", e))
        }
    }

    /// Bridge a codec error into a `FlowError`, preserving the Display headline,
    /// depth-bounded `source()` chain, and `Debug` representation plus the
    /// `#[track_caller]` imageflow call site.
    #[track_caller]
    pub(crate) fn from_codec_error<E: ::std::error::Error + ?Sized>(
        kind: ErrorKind,
        context: &str,
        e: &E,
    ) -> FlowError {
        use ::std::fmt::Write;
        const MAX_SOURCE_DEPTH: usize = 32;
        let mut message = format!("{kind:?}: {context}: {e}");
        let mut source = e.source();
        let mut depth = 0;
        while let Some(s) = source
            && depth < MAX_SOURCE_DEPTH
        {
            let _ = write!(message, "\n  caused by: {s}");
            source = s.source();
            depth += 1;
        }
        let _ = write!(message, "\n{e:?}");
        FlowError::without_location(kind, message).track()
    }

    /// Bridge a typed `whereat::At<E>` error into a `FlowError`, preserving
    /// initial crate metadata, full `file:line:col` frames, crate boundaries,
    /// skipped-frame contexts, attached aside errors, and the `source()` chain.
    #[track_caller]
    pub(crate) fn from_at_error<E: ::std::error::Error>(
        kind: ErrorKind,
        context: &str,
        at: &::whereat::At<E>,
    ) -> FlowError {
        use ::std::fmt::Write;
        const MAX_SOURCE_DEPTH: usize = 32;
        let headline = format!("{at}");
        let mut message = format!("{kind:?}: {context}: {headline}");
        let mut source = ::std::error::Error::source(at);
        let mut depth = 0;
        while let Some(s) = source
            && depth < MAX_SOURCE_DEPTH
        {
            let s_text = format!("{s}");
            if depth > 0 || !headline.contains(&s_text) {
                let _ = write!(message, "\n  caused by: {s_text}");
            }
            source = s.source();
            depth += 1;
        }
        if let Some(info) = at.crate_info() {
            let _ = write!(message, "\n  crate: {}", info.name());
        }
        let _ = write!(message, "\n{}", at.full_trace());
        FlowError::without_location(kind, message).track()
    }

    /// Bridge an erased dynamic codec error (`zencodec::BoxedError`) into a
    /// `FlowError`. When the chain contains a `whereat::At<zencodec::CodecError>`,
    /// renders its crate metadata and `full_trace()` (retaining columns, crate
    /// boundaries, and skipped-frame contexts that `Debug` omits).
    #[cfg(any(
        feature = "bmp",
        feature = "gif",
        feature = "tiff",
        feature = "ico",
        feature = "raw",
        feature = "zen-codecs"
    ))]
    #[track_caller]
    pub(crate) fn from_dyn_codec_error(
        kind: ErrorKind,
        context: &str,
        e: &(dyn ::std::error::Error + 'static),
    ) -> FlowError {
        if let Some(at) = e.downcast_ref::<::whereat::At<::zc::CodecError>>() {
            return Self::from_at_error(kind, context, at);
        }
        if let Some(at) = ::zc::find_cause::<::whereat::At<::zc::CodecError>>(e) {
            return Self::from_at_error(kind, context, at);
        }
        Self::from_codec_error(kind, context, e)
    }
}

#[test]
fn test_stop_reason_to_flow_error() {
    let err: FlowError = enough::StopReason::Cancelled.into();
    assert_eq!(err.kind, ErrorKind::OperationCancelled);
    assert_eq!(err.category(), ErrorCategory::OperationCancelled);
    assert_eq!(err.category().http_status_code(), 499);
    assert!(err.message.is_empty());

    let err: FlowError = enough::StopReason::TimedOut.into();
    assert_eq!(err.kind, ErrorKind::OperationTimedOut);
    assert_eq!(err.category(), ErrorCategory::OperationTimedOut);
    assert_eq!(err.category().http_status_code(), 504);
    assert_eq!(err.to_error_details().reason.as_deref(), Some("timed_out"));
    assert!(err.message.contains("timed out"));
}

#[test]
fn test_flow_error_size() {
    // 88 bytes. Interning &'string str and bringing CodeLocation down to 8 bytes would -16
    // Replacing smallvec with a enum::one/enum::many(Box<Vec>) would reduce another 12
    // Down to 60 bytes

    // Would require implementation of array-backed lockless string interning

    // ErrorKind takes 12 bytes right now. Could be reduced to 8 by flattening CError
    // &'static str takes 16 bytes. (length)
    // CodeLocation takes 24 bytes. If we interned strings we could get this down to 8 bytes.

    // Vec<> and String take 24 bytes each.
    // Sizeof Option<Box> is 8 bytes

    //print!("size_of(ErrorKind) = {}; ", std::mem::size_of::<ErrorKind>());
    //print!("size_of(String) = {}; ", std::mem::size_of::<String>());
    print!("size_of(CodeLocation) = {}; ", std::mem::size_of::<CodeLocation>());
    // SmallVec is 40 bytes.
    // print!("size_of(::smallvec::SmallVec<[CodeLocation;1]>) = {}; ", std::mem::size_of::<::smallvec::SmallVec<[CodeLocation;1]>>());

    print!("size_of(FlowError) = {} bytes;  ", std::mem::size_of::<FlowError>());
    assert!(std::mem::size_of::<FlowError>() <= 64);
}

/// Proves `FlowError::from_codec_error` bridges a zencodec-shaped error losslessly:
/// the whereat location trace, the nested source chain, and the readable Display
/// headline all survive the `Box<dyn Error>` type-erasure.
#[cfg(test)]
mod codec_error_bridge_tests {
    use super::*;

    /// Nested cause — its Display text must survive the source-chain walk.
    #[derive(Debug)]
    struct InnerCause;
    impl ::std::fmt::Display for InnerCause {
        fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
            write!(f, "inner-cause-text")
        }
    }
    impl ::std::error::Error for InnerCause {}

    /// Top error carrying a source, mimicking a codec error with a nested cause.
    #[derive(Debug)]
    struct TopError {
        cause: InnerCause,
    }
    impl ::std::fmt::Display for TopError {
        fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
            write!(f, "top-error-text")
        }
    }
    impl ::std::error::Error for TopError {
        fn source(&self) -> Option<&(dyn ::std::error::Error + 'static)> {
            Some(&self.cause)
        }
    }

    #[test]
    fn from_codec_error_is_lossless() {
        // Wrap in a whereat At with trace frames exactly as zencodec does, then erase
        // to the BoxedError shape the dyn boundary actually hands imageflow.
        let at = ::whereat::At::wrap(TopError { cause: InnerCause }).at().at();
        let boxed: Box<dyn ::std::error::Error + Send + Sync> = Box::new(at);

        let fe = FlowError::from_codec_error(ErrorKind::ImageDecodingError, "unit probe", &*boxed);

        // (1) human-readable Display headline preserved (what the old bridge kept):
        assert!(fe.message.contains("top-error-text"), "Display headline lost: {}", fe.message);
        // (2) nested source cause preserved via the source() walk:
        assert!(
            fe.message.contains("caused by: inner-cause-text"),
            "source chain lost: {}",
            fe.message
        );
        // (3) whereat trace preserved — At's Debug emits the captured frame locations,
        //     which point at THIS file. This is the part the old `{}` bridge dropped.
        assert!(fe.message.contains("errors.rs"), "whereat trace lost: {}", fe.message);
        // context + kind present, and the imageflow call site was recorded:
        assert!(fe.message.contains("unit probe"));
        assert!(fe.message.contains("ImageDecodingError"));
        assert!(
            fe.trace().is_some_and(|t| t.frame_count() > 0),
            "imageflow call-site location not recorded"
        );

        // Regression guard: the OLD bridge used `{}` (At's Display), which drops the
        // trace. Confirm Display alone really lacks it, so this test proves the fix.
        assert!(
            !format!("{boxed}").contains("errors.rs"),
            "At Display unexpectedly carried the trace; test no longer proves the fix"
        );
    }

    #[test]
    fn from_at_error_preserves_columns_skip_context_and_caller() {
        let line_a = line!() + 1;
        let at = ::whereat::At::wrap(TopError { cause: InnerCause }).at();
        let at = at.at_skipped_frames().at_str("macroblock row 42");
        let line_b = line!() + 1;
        let at = at.at();

        let caller_line = line!() + 1;
        let fe = FlowError::from_at_error(ErrorKind::ImageDecodingError, "at probe", &at);

        assert!(fe.message.contains("top-error-text"), "missing headline: {}", fe.message);
        assert!(
            fe.message.contains("caused by: inner-cause-text"),
            "missing source chain: {}",
            fe.message
        );
        // Full trace retains columns and skipped-frame context (which Debug omits).
        assert!(
            fe.message.contains(&format!("errors.rs:{line_a}:")),
            "missing first frame with column: {}",
            fe.message
        );
        assert!(
            fe.message.contains(&format!("errors.rs:{line_b}:")),
            "missing second frame with column: {}",
            fe.message
        );
        assert!(
            fe.message.contains("macroblock row 42"),
            "skipped-frame context lost: {}",
            fe.message
        );
        let first_line =
            fe.trace().and_then(|t| t.frames().next()).and_then(|f| f.location()).map(|l| l.line());
        assert_eq!(first_line, Some(caller_line), "caller line mismatch: {:?}", fe.trace());
    }

    #[test]
    fn cstring_truncation_keeps_prefix_plus_marker_before_nul() {
        use super::writing_to_slices::{NonAllocatingFormatter, WriteResult};
        let long_msg = "A".repeat(200);
        let marker = "...[TRUNC]";
        let mut buf = [0xFFu8; 64];
        let res = NonAllocatingFormatter(&long_msg)
            .write_and_write_errors_to_cstring_slice(&mut buf, Some(marker));
        assert!(matches!(res, WriteResult::TruncatedAt(_)), "expected truncation, got: {res:?}");
        let n = res.bytes_written();
        assert_eq!(n, 63, "expected prefix + marker = 63 bytes, got {n}");
        assert_eq!(buf[63], 0, "expected NUL terminator at byte 63");
        let s = std::str::from_utf8(&buf[..n]).expect("valid utf8");
        assert!(s.starts_with("AAAA"), "prefix overwritten or truncated early: {s:?}");
        assert!(s.ends_with(marker), "missing truncation marker at end: {s:?}");
    }

    #[cfg(feature = "zen-codecs")]
    #[test]
    fn map_codec_error_tracks_caller_and_mozjpeg_stop() {
        use crate::codecs::zen_decoder::map_codec_error;
        let first_line = |fe: &FlowError| {
            fe.trace().and_then(|t| t.frames().next()).and_then(|f| f.location()).map(|l| l.line())
        };
        let err_c = mozjpeg_rs::Error::Cancelled;
        let line_1 = line!() + 1;
        let fe_1 = map_codec_error(ErrorKind::ImageEncodingError, "mozjpeg cancel", &err_c);
        assert_eq!(fe_1.kind, ErrorKind::OperationCancelled);
        assert_eq!(first_line(&fe_1), Some(line_1), "map_codec_error must record caller line");

        let err_t = mozjpeg_rs::Error::TimedOut;
        let line_2 = line!() + 1;
        let fe_2 = map_codec_error(ErrorKind::ImageEncodingError, "mozjpeg timeout", &err_t);
        assert_eq!(fe_2.kind, ErrorKind::OperationTimedOut);
        assert_eq!(fe_2.category(), ErrorCategory::OperationTimedOut);
        assert_eq!(first_line(&fe_2), Some(line_2), "distinct call sites must keep distinct lines");
        assert_ne!(first_line(&fe_1), first_line(&fe_2));
    }

    #[test]
    fn flow_error_track_preserves_call_site_line() {
        let first_loc = |fe: &FlowError| {
            fe.trace()
                .and_then(|t| t.frames().next())
                .and_then(|f| f.location())
                .map(|l| (l.file(), l.line()))
        };

        // Note: `.map_err(|e| e.track())` preserves the exact call-site file/line,
        // whereas passing `FlowError::track` directly as a fn item records
        // `core/src/ops/function.rs` inside `FnOnce::call_once`.
        let line_closure = line!() + 3;
        let err_closure: Result<()> =
            Err(FlowError::without_location(ErrorKind::InvalidArgument, String::new()))
                .map_err(|e| e.track());
        let loc_closure = first_loc(&err_closure.unwrap_err());

        let line_at_compat = line!() + 3;
        let err_at_compat: Result<()> =
            Err(FlowError::without_location(ErrorKind::InvalidArgument, String::new()))
                .map_err(|e| e.at(here!()));
        let loc_at_compat = first_loc(&err_at_compat.unwrap_err());

        assert!(
            loc_closure.is_some_and(|(f, l)| f.ends_with("errors.rs") && l == line_closure),
            "closure .map_err(|e| e.track()) lost call site: got {loc_closure:?}, expected line {line_closure}"
        );
        assert!(
            loc_at_compat.is_some_and(|(f, l)| f.ends_with("errors.rs") && l == line_at_compat),
            "compat .map_err(|e| e.at(here!())) lost call site: got {loc_at_compat:?}, expected line {line_at_compat}"
        );
    }
}

/// Fuck the description() method. It prevents lazy-allocating solutions.
impl ::std::error::Error for FlowError {
    fn description(&self) -> &str {
        &self.message
    }
}

impl FlowError {
    /// Create a FlowError without a recorded stack location
    pub fn without_location(kind: ErrorKind, message: String) -> Self {
        FlowError {
            kind,
            message,
            trace: ::whereat::AtTraceBoxed::new(),
            node: None,
            details: None,
        }
    }

    /// Return the underlying `whereat::AtTrace`, if any frame has been recorded.
    pub fn trace(&self) -> Option<&::whereat::AtTrace> {
        self.trace.as_ref()
    }

    /// Append the caller's stack location to the `whereat` trace via `#[track_caller]`.
    /// Zero-allocation on `ErrorKind::AllocationFailed`.
    #[track_caller]
    pub fn track(mut self) -> FlowError {
        if self.kind.is_oom() {
            return self;
        }
        let t = self.trace.get_or_insert_mut();
        if t.crate_info().is_none() {
            t.set_crate_info(crate::at_crate_info());
        }
        t.push(::whereat::AtFrameOwned::new(Some(::std::panic::Location::caller())));
        self
    }

    /// Backwards-compatible alias for [`FlowError::track`].
    #[track_caller]
    pub fn at(self, _c: CodeLocation) -> FlowError {
        self.track()
    }

    // We have not yet implemented FFI-recoverable errors of any kind (nor do they yet seem useful)
    pub fn recoverable(&self) -> bool {
        false
    }

    pub fn category(&self) -> ErrorCategory {
        self.kind.category()
    }

    pub fn panic(&self) -> ! {
        eprintln!("{}", self);
        panic!("{}", self);
    }

    /// Create a FlowError (InvalidJson) from ::serde_json::Error
    /// Tries to include relevant context (like an annotated source line)
    ///
    pub fn from_serde(e: ::serde_json::Error, json_bytes: &[u8], type_name: &str) -> FlowError {
        let str_result = ::std::str::from_utf8(json_bytes);
        let line_ix = e.line() - 1;
        let col_ix = e.column() - 1;
        if let Ok(s) = str_result {
            let annotated_line = s
                .lines()
                .nth(line_ix)
                .map(|line| {
                    if col_ix < line.len() {
                        format!("{}>{}", &line[..col_ix], &line[col_ix..])
                    } else {
                        line.to_owned()
                    }
                })
                .unwrap_or_else(|| "[input line not found]".to_owned());
            FlowError::without_location(
                ErrorKind::Category(ErrorCategory::InvalidJson),
                format!("Json <{}> Error: {}: {}", type_name, e, annotated_line),
            )
        } else {
            FlowError::without_location(
                ErrorKind::Category(ErrorCategory::InvalidJson),
                format!("Invalid UTF-8, JSON Parsing Failed: {}", e),
            )
        }
    }
    pub fn from_layout(e: LayoutError) -> FlowError {
        FlowError::without_location(ErrorKind::LayoutError, format!("LayoutError: {:?}", e))
    }
    pub fn from_layout_for(e: LayoutError, context: &dyn std::fmt::Debug) -> FlowError {
        FlowError::without_location(
            ErrorKind::LayoutError,
            format!("LayoutError: {:?} for {:?}", e, context),
        )
    }
}

/// The only difference between display and debug is that display prepends the category
impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:?}: {:?}", self.category(), self)
    }
}

impl fmt::Debug for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.message.is_empty() {
            writeln!(f, "{:?} at", self.kind)?;
        } else {
            writeln!(f, "{} at", self.message)?;
        }

        // If CI was used, we assume a publicly-accessible commit
        // And we assume that any recorded stack frames are from within the `imageflow` repository.
        // Click-to-source is handy

        let url = if ::imageflow_types::version::built_on_ci() {
            let repo = ::imageflow_types::version::git_username_and_repo();
            let commit = ::imageflow_types::version::git_commit();
            Some(format!("https://github.com/{}/blob/{}/", repo, commit))
        } else {
            None
        };

        if let Some(trace) = self.trace.as_ref() {
            for frame in trace.frames() {
                if let Some(loc) = frame.location() {
                    writeln!(f, "{}:{}:{}", loc.file(), loc.line(), loc.column())?;

                    if let Some(ref url) = url {
                        writeln!(f, "{}{}#L{}", url, loc.file().replace('\\', "/"), loc.line())?;
                    }
                }
            }
        }
        if let Some(ref n) = self.node {
            write!(f, "Active node:\n{:#?}\n", n)?;
        }
        Ok(())
    }
}

/// The highest-level error enumeration.
/// All errors should be able to map to one of these.
///
#[repr(u32)]
#[derive(Debug, PartialEq, Clone, Copy, Eq)]
pub enum ErrorCategory {
    /// No error
    Ok = 0,
    /// The process was unable to allocate necessary memory (bitmaps are large arrays - often 80MB+ in size)
    OutOfMemory = 1,

    /// An invalid parameter was provided to Imageflow
    ArgumentInvalid = 2,

    /// The JSON provided was invalid
    InvalidJson = 3,

    /// Image should have been but could not be decoded
    ImageMalformed = 4,
    /// No support for decoding this type of image (or subtype)
    ImageTypeNotSupported = 5,

    /// Invalid parameters were found in a operation node
    NodeArgumentInvalid = 6,
    /// The graph is invalid; it may have cycles, or have nodes connected in ways they do not support.
    GraphInvalid = 7,
    /// An operation described in the job is not supported
    ActionNotSupported = 8,

    /// An operation is forbidden by the active Imageflow security policy
    ActionForbidden = 9,

    /// The imageflow server requires authorization to complete the request
    AuthorizationRequired = 10,

    /// A valid license is needed for the specified job
    LicenseError = 11,

    /// The primary file/remote resource for this job was not found
    PrimaryResourceNotFound = 12,

    /// A file or remote resource was not found
    SecondaryResourceNotFound = 13,

    /// A request to an upstream server timed out
    UpstreamTimeout = 14,

    /// An upstream server failed to respond correctly (not a 404, but some other error)
    UpstreamError = 15,

    /// An I/O error of some kind occurred (this may be related to file locks or permissions or something else)
    IoError = 16,

    /// The job could not be completed; the graph could not be executed within a reasonable number of passes.
    NoSolutionFound = 17,

    /// Possible bug (please report these): An internal error has occurred
    InternalError = 18,

    /// The category of the error is unknown
    Unknown = 19,
    /// A custom error defined by a third-party plugin
    Custom = 20,
    OperationCancelled = 21,
    OperationTimedOut = 22,
}

impl ErrorCategory {
    fn to_i32(self) -> i32 {
        self as i32
    }
    /// Used by the C abi, unfortunately.
    pub fn to_outward_error_code(&self) -> i32 {
        self.to_i32()
    }

    pub fn process_exit_code(&self) -> i32 {
        match *self {
            ErrorCategory::ArgumentInvalid
            | ErrorCategory::GraphInvalid
            | ErrorCategory::ActionNotSupported
            | ErrorCategory::NodeArgumentInvalid => 64, //EX_USAGE
            ErrorCategory::InvalidJson
            | ErrorCategory::ImageMalformed
            | ErrorCategory::ImageTypeNotSupported => 65, //EX_DATAERR
            ErrorCategory::SecondaryResourceNotFound | ErrorCategory::PrimaryResourceNotFound => 66, // EX_NOINPUT
            ErrorCategory::UpstreamError | ErrorCategory::UpstreamTimeout => 69, //EX_UNAVAILABLE
            ErrorCategory::InternalError
            | ErrorCategory::NoSolutionFound
            | ErrorCategory::Custom
            | ErrorCategory::Unknown => 70, //EX_SOFTWARE
            ErrorCategory::OutOfMemory => 71, // EX_TEMPFAIL 75 or EX_OSERR   71 ?
            ErrorCategory::IoError => 74,     //EX_IOERR
            ErrorCategory::ActionForbidden => 77, //EX_NOPERM
            ErrorCategory::LicenseError => 402,
            ErrorCategory::AuthorizationRequired => 401,
            ErrorCategory::Ok => 0,
            ErrorCategory::OperationCancelled => 130,
            ErrorCategory::OperationTimedOut => 124,
        }
    }
    pub fn http_status_code(&self) -> i32 {
        match *self {
            ErrorCategory::Ok => 200,

            ErrorCategory::ArgumentInvalid
            | ErrorCategory::GraphInvalid
            | ErrorCategory::NodeArgumentInvalid
            | ErrorCategory::ActionNotSupported
            | ErrorCategory::InvalidJson
            | ErrorCategory::ImageMalformed
            | ErrorCategory::ImageTypeNotSupported => 400,

            ErrorCategory::AuthorizationRequired => 401,
            ErrorCategory::LicenseError => 402,
            ErrorCategory::ActionForbidden => 403,
            ErrorCategory::PrimaryResourceNotFound => 404,

            ErrorCategory::SecondaryResourceNotFound
            | ErrorCategory::InternalError
            | ErrorCategory::Unknown
            | ErrorCategory::NoSolutionFound
            | ErrorCategory::Custom
            | ErrorCategory::IoError => 500,

            ErrorCategory::UpstreamError => 502,
            ErrorCategory::OutOfMemory => 503,
            ErrorCategory::UpstreamTimeout | ErrorCategory::OperationTimedOut => 504,
            ErrorCategory::OperationCancelled => 499,
        }
    }

    pub fn to_imageflow_category_code(&self) -> i32 {
        *self as i32
    }
}

/// A buffer for errors/panics that can occur when libimageflow is being used via FFI
pub struct OutwardErrorBuffer {
    category: ErrorCategory,
    last_panic: Option<Box<dyn Any>>,
    // Boxed to keep `ThreadSafeContext` compact (saves 80 bytes inline on every
    // healthy context, with zero allocation until an error actually occurs).
    last_error: Option<Box<FlowError>>,
}
impl Default for OutwardErrorBuffer {
    fn default() -> Self {
        Self::new()
    }
}
impl OutwardErrorBuffer {
    pub fn new() -> OutwardErrorBuffer {
        OutwardErrorBuffer { category: ErrorCategory::Ok, last_error: None, last_panic: None }
    }
    /// Sets the last panic (but only if none is set)
    /// We always prefer to keep the earliest panic
    pub fn try_set_panic_error(&mut self, value: Box<dyn Any>) -> bool {
        if self.last_panic.is_none() {
            self.category = ErrorCategory::InternalError;
            self.last_panic = Some(value);
            true
        } else {
            false
        }
    }
    /// Sets the last error (but only if none is set)
    /// We always prefer to keep the earliest error, as it is likely the root problem
    pub fn try_set_error(&mut self, error: FlowError) -> bool {
        if self.category == ErrorCategory::Ok && self.last_error.is_none() {
            self.category = error.category();
            if !error.kind.is_oom() {
                self.last_error = Some(Box::new(error));
            }
            true
        } else {
            false
        }
    }
    pub fn has_error(&self) -> bool {
        self.category != ErrorCategory::Ok
    }

    pub fn category(&self) -> ErrorCategory {
        self.category
    }
    pub fn recoverable(&self) -> bool {
        if self.category == ErrorCategory::Ok {
            true
        } else if let Some(ref e) = self.last_error {
            self.last_panic.is_none() && e.recoverable()
        } else {
            false
        }
    }

    pub fn try_clear(&mut self) -> bool {
        if self.recoverable() {
            self.last_error = None;
            self.category = ErrorCategory::Ok;
            true
        } else {
            false
        }
    }

    pub fn get_json_response_for_error(&self) -> Option<JsonResponse> {
        if let Some(error) = self.last_error.as_ref() {
            return Some(JsonResponse::from_flow_error(error));
        }
        if let Some(error) = self.last_panic.as_ref() {
            return Some(JsonResponse::from_panic(error));
        }
        None
    }

    /// We need a zero-allocation write in case this is OOM
    pub fn get_buffer_writer(&self) -> writing_to_slices::NonAllocatingFormatter<&Self> {
        writing_to_slices::NonAllocatingFormatter(self)
    }
}

impl std::fmt::Display for OutwardErrorBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if self.category != ErrorCategory::Ok {
            write!(f, "{:?}: ", self.category)?;
        }
        if self.last_error.is_some() && self.last_panic.is_some() {
            writeln!(f, "2 errors:")?;
        }

        if let Some(ref panic) = self.last_panic {
            write!(f, "{}", PanicFormatter(panic))?;
        }
        if let Some(ref error) = self.last_error {
            writeln!(f, "{:?}", error)?;
        } else if self.last_panic.is_none() && self.category != ErrorCategory::Ok {
            writeln!(f, "Allocation failed (no detail buffer allocated)")?;
        }
        Ok(())
    }
}

/// Implement Display for various Any types that are raised via Panic
/// Currently only implemented for owned and static strings
pub struct PanicFormatter<'a>(pub &'a dyn Any);
impl<'a> std::fmt::Display for PanicFormatter<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if let Some(str) = self.0.downcast_ref::<String>() {
            writeln!(f, "panicked: {}", str)?;
        } else if let Some(str) = self.0.downcast_ref::<&str>() {
            writeln!(f, "panicked: {}", str)?;
        }
        Ok(())
    }
}

pub mod writing_to_slices {
    use ::std;
    use ::std::any::Any;
    use ::std::cmp;
    use ::std::fmt;
    use ::std::io;
    use ::std::io::Write;

    #[derive(Debug)]
    pub enum WriteResult {
        AllWritten(usize),
        TruncatedAt(usize),
        Error { bytes_written: usize, error: std::io::Error },
    }

    impl WriteResult {
        pub fn from(bytes_written: usize, result: std::io::Result<()>) -> WriteResult {
            let error_kind = result.as_ref().map_err(|e| e.kind()).err();
            match error_kind {
                Some(std::io::ErrorKind::WriteZero) => WriteResult::TruncatedAt(bytes_written),
                Some(error) => WriteResult::Error { bytes_written, error: result.unwrap_err() },
                None => WriteResult::AllWritten(bytes_written),
            }
        }
        pub fn bytes_written(&self) -> usize {
            match *self {
                WriteResult::AllWritten(v) | WriteResult::TruncatedAt(v) => v,
                WriteResult::Error { bytes_written, .. } => bytes_written,
            }
        }
        pub fn is_ok(&self) -> bool {
            matches!(*self, WriteResult::AllWritten(_))
        }
    }

    pub struct SwapDebugAndDisplay<T>(pub T)
    where
        T: std::fmt::Debug + std::fmt::Display;
    impl<T> std::fmt::Debug for SwapDebugAndDisplay<T>
    where
        T: std::fmt::Debug + std::fmt::Display,
    {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(f, "{}", self.0)
        }
    }
    impl<T> std::fmt::Display for SwapDebugAndDisplay<T>
    where
        T: std::fmt::Debug + std::fmt::Display,
    {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            write!(f, "{:?}", self.0)
        }
    }
    pub struct NonAllocatingFormatter<T>(pub T)
    where
        T: std::fmt::Display;

    impl<T> NonAllocatingFormatter<T>
    where
        T: std::fmt::Display,
    {
        pub fn write_to_slice(&self, buffer: &mut [u8]) -> WriteResult {
            let mut cursor = NonAllocatingCursor::new(buffer);
            let result = write!(&mut cursor, "{}", self.0);
            WriteResult::from(cursor.position(), result)
        }

        /// if returned boolean is true, then truncation occurred.
        pub fn write_and_write_errors_to_slice(
            &self,
            buffer: &mut [u8],
            append_when_truncated: Option<&str>,
        ) -> WriteResult {
            let capacity = buffer.len();
            let reserve_bytes = append_when_truncated.map(|s| s.len()).unwrap_or(0);
            if reserve_bytes >= capacity {
                WriteResult::TruncatedAt(0)
            } else {
                match self.write_to_slice(&mut buffer[..capacity - reserve_bytes]) {
                    WriteResult::Error { bytes_written, error } => {
                        let mut cursor = NonAllocatingCursor::new(&mut buffer[bytes_written..]);
                        let _ = write!(&mut cursor, "\nerror serialization failed: {:#?}\n", error);
                        WriteResult::Error {
                            bytes_written: bytes_written + cursor.position(),
                            error,
                        }
                    }
                    WriteResult::TruncatedAt(bytes_written) if append_when_truncated.is_some() => {
                        let mut cursor = NonAllocatingCursor::new(&mut buffer[bytes_written..]);
                        let _ = write!(&mut cursor, "{}", append_when_truncated.unwrap());
                        WriteResult::TruncatedAt(bytes_written + cursor.position())
                    }
                    other => other,
                }
            }
        }

        pub fn write_and_write_errors_to_cstring_slice(
            &self,
            buffer: &mut [u8],
            append_when_truncated: Option<&str>,
        ) -> WriteResult {
            let capacity = buffer.len();
            if capacity < 2 {
                WriteResult::TruncatedAt(0)
            } else {
                let result = self.write_and_write_errors_to_slice(
                    &mut buffer[..capacity - 1],
                    append_when_truncated,
                );
                //Remove null characters
                for byte in buffer[..result.bytes_written()].iter_mut() {
                    if *byte == 0 {
                        *byte = 32; //spaces??
                    }
                }
                // Add null terminating character
                buffer[result.bytes_written()] = 0;
                result
            }
        }
    }

    /// Unlike `io::Cursor`, this does not box (allocate) a `WriteZero` error result
    ///
    #[derive(Debug)]
    struct NonAllocatingCursor<'a> {
        inner: &'a mut [u8],
        pos: u64,
    }

    impl<'a> NonAllocatingCursor<'a> {
        pub fn new(buffer: &'a mut [u8]) -> NonAllocatingCursor<'a> {
            NonAllocatingCursor { inner: buffer, pos: 0 }
        }
        pub fn position(&self) -> usize {
            cmp::min(
                usize::try_from(self.pos).expect("Error serialization cursor has exceeded 2GB"),
                self.inner.len(),
            )
        }
    }

    impl<'a> Write for NonAllocatingCursor<'a> {
        #[inline]
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let pos = cmp::min(self.pos, self.inner.len() as u64);
            let amt = (&mut self.inner[(pos as usize)..]).write(data)?;
            self.pos += amt as u64;
            Ok(amt)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn write_all(&mut self, mut buf: &[u8]) -> io::Result<()> {
            while !buf.is_empty() {
                match self.write(buf) {
                    Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                    Ok(n) => buf = &buf[n..],
                    Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }
    }

    #[test]
    fn test_write_cstr() {
        let a = NonAllocatingFormatter("hello");

        let mut large = [0u8; 100];

        assert!(a.write_and_write_errors_to_cstring_slice(&mut large, None).is_ok());
        assert_eq!(b"hello\0"[..], large[..6]);

        let mut small = [0u8; 5];

        let result = a.write_and_write_errors_to_cstring_slice(&mut small, None);
        assert!(!result.is_ok());
        assert_eq!(result.bytes_written(), 4);
    }

    #[test]
    fn test_outward_error_buffer_states_and_synthetic_oom() {
        use super::*;

        // Healthy state
        let mut buf = OutwardErrorBuffer::new();
        assert!(!buf.has_error());
        assert!(buf.recoverable());
        assert!(buf.get_json_response_for_error().is_none());

        // Synthetic OOM: category-only, no boxed FlowError, non-recoverable, first-error retained
        assert!(buf.try_set_error(FlowError::without_location(
            ErrorKind::AllocationFailed,
            String::new(),
        )));
        assert!(buf.has_error());
        assert_eq!(buf.category(), ErrorCategory::OutOfMemory);
        assert!(!buf.recoverable());
        assert!(!buf.try_clear());
        assert!(buf.get_json_response_for_error().is_none());
        // Second error does not overwrite earliest OOM.
        assert!(!buf.try_set_error(FlowError::without_location(
            ErrorKind::InvalidArgument,
            "later".to_owned(),
        )));
        assert_eq!(buf.category(), ErrorCategory::OutOfMemory);
        let mut out = [0u8; 128];
        let res = buf.get_buffer_writer().write_and_write_errors_to_cstring_slice(&mut out, None);
        assert!(res.is_ok());
        let text = std::str::from_utf8(&out[..res.bytes_written()]).unwrap();
        assert!(text.contains("OutOfMemory"), "got: {text}");

        // Ordinary error: produces JSON response with data="none" and error_details.
        let mut ord = OutwardErrorBuffer::new();
        assert!(ord.try_set_error(FlowError::without_location(
            ErrorKind::InvalidArgument,
            "bad arg".to_owned(),
        )));
        assert!(ord.has_error());
        assert!(!ord.recoverable());
        let resp = ord.get_json_response_for_error().expect("ordinary error produces JSON");
        assert_eq!(resp.status_code, 400);

        // Panic-only state: produces 500 JSON response.
        let mut panicked = OutwardErrorBuffer::new();
        assert!(panicked.try_set_panic_error(Box::new("boom")));
        assert!(panicked.has_error());
        assert!(!panicked.recoverable());
        let p_resp = panicked.get_json_response_for_error().expect("panic produces JSON");
        assert_eq!(p_resp.status_code, 500);
    }

    #[test]
    fn error_category_discriminants_match_abi_table() {
        use crate::ErrorCategory;
        let expected: &[(ErrorCategory, i32)] = &[
            (ErrorCategory::Ok, 0),
            (ErrorCategory::OutOfMemory, 1),
            (ErrorCategory::ArgumentInvalid, 2),
            (ErrorCategory::InvalidJson, 3),
            (ErrorCategory::ImageMalformed, 4),
            (ErrorCategory::ImageTypeNotSupported, 5),
            (ErrorCategory::NodeArgumentInvalid, 6),
            (ErrorCategory::GraphInvalid, 7),
            (ErrorCategory::ActionNotSupported, 8),
            (ErrorCategory::ActionForbidden, 9),
            (ErrorCategory::AuthorizationRequired, 10),
            (ErrorCategory::LicenseError, 11),
            (ErrorCategory::PrimaryResourceNotFound, 12),
            (ErrorCategory::SecondaryResourceNotFound, 13),
            (ErrorCategory::UpstreamTimeout, 14),
            (ErrorCategory::UpstreamError, 15),
            (ErrorCategory::IoError, 16),
            (ErrorCategory::NoSolutionFound, 17),
            (ErrorCategory::InternalError, 18),
            (ErrorCategory::Unknown, 19),
            (ErrorCategory::Custom, 20),
            (ErrorCategory::OperationCancelled, 21),
            (ErrorCategory::OperationTimedOut, 22),
        ];
        for &(cat, code) in expected {
            assert_eq!(
                cat.to_imageflow_category_code(),
                code,
                "category code mismatch for {cat:?}"
            );
            assert_eq!(cat.to_outward_error_code(), code, "outward code mismatch for {cat:?}");
        }
    }
}
