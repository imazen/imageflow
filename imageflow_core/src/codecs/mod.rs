use crate::for_other_imageflow_crates::preludes::external_without_std::*;
use crate::{Context, ErrorCategory, ErrorKind, FlowError, JsonResponse, Result};
use std::sync::*;

use crate::io::IoProxy;
use imageflow_types::IoDirection;
use std::any::Any;
use std::borrow::BorrowMut;
use std::ops::DerefMut;
use uuid::Uuid;

#[cfg(feature = "zen-codecs")]
pub fn write_png<T: AsRef<std::path::Path>>(
    path: T,
    bitmap: &crate::graphics::bitmaps::Bitmap,
) -> Result<()> {
    use std::io::Write;
    use zc::encode::{DynEncoderConfig, EncodeJob as _};

    let view = bitmap.as_pixel_view();
    let config = zenpng::PngEncoderConfig::new()
        .with_compression(zenpng::Compression::Fast)
        .with_max_threads(4);
    let enc = config.dyn_job().into_encoder().map_err(|e| {
        FlowError::from_dyn_codec_error(ErrorKind::ImageEncodingError, "zenpng encoder init", &*e)
    })?;
    let out = enc.encode(view).map_err(|e| {
        FlowError::from_dyn_codec_error(ErrorKind::ImageEncodingError, "zenpng encode", &*e)
    })?;
    let mut file = std::fs::File::create(path)
        .map_err(|e| nerror!(ErrorKind::InvalidOperation, "Failed to create PNG file: {}", e))?;
    let png_bytes = out.into_vec();
    file.write_all(&png_bytes)
        .map_err(|e| nerror!(ErrorKind::InvalidOperation, "Failed to write PNG file: {}", e))?;
    Ok(())
}

#[cfg(not(feature = "zen-codecs"))]
pub fn write_png<T: AsRef<std::path::Path>>(
    _path: T,
    _bitmap: &crate::graphics::bitmaps::Bitmap,
) -> Result<()> {
    Err(nerror!(ErrorKind::CodecDisabledError, "PNG writing requires the 'zen-codecs' feature"))
}

mod auto;
pub mod capabilities;
pub(crate) mod cms;
pub(crate) mod source_profile;

// Zen codec adapters (zencodec dyn dispatch). The decoder bridge is also
// needed by `bmp`, `gif`, `tiff`, `ico`, and `raw`.
#[cfg(any(feature = "bmp", feature = "gif", feature = "tiff", feature = "ico", feature = "raw"))]
pub(crate) mod zen_decoder;
#[cfg(any(feature = "zen-codecs", feature = "gif"))]
pub(crate) mod zen_encoder;

use crate::graphics::bitmaps::BitmapKey;

pub trait DecoderFactory {
    fn create(c: &Context, io: &mut IoProxy, io_id: i32) -> Option<Result<Box<dyn Decoder>>>;
}
pub trait Decoder: Any {
    fn initialize(&mut self, c: &Context) -> Result<()>;
    fn get_unscaled_image_info(&mut self, c: &Context) -> Result<s::ImageInfo>;
    fn get_scaled_image_info(&mut self, c: &Context) -> Result<s::ImageInfo>;
    fn get_exif_rotation_flag(&mut self, c: &Context) -> Result<Option<i32>>;
    fn tell_decoder(&mut self, c: &Context, tell: s::DecoderCommand) -> Result<()>;
    fn read_frame(&mut self, c: &Context) -> Result<BitmapKey>;
    fn has_more_frames(&mut self) -> Result<bool>;
    fn as_any(&self) -> &dyn Any;
}
pub trait Encoder {
    // GIF encoder will need to know if transparency is required (we could guess based on first input frame)
    // If not required, we can do frame shrinking and delta encoding. Otherwise we have to
    // encode entire frames and enable transparency (default)
    fn write_frame(
        &mut self,
        c: &Context,
        preset: &s::EncoderPreset,
        frame: BitmapKey,
        decoder_io_ids: &[i32],
    ) -> Result<s::EncodeResult>;

    fn into_io(self: Box<Self>) -> Result<IoProxy>;

    /// Whether this encoder writes multiple animation frames (e.g., GIF,
    /// animated WebP). Still-image encoders (JPEG, PNG, AVIF, JXL, BMP) return
    /// `false`: only frame 0 is encoded and subsequent frames in an animated
    /// graph are skipped cleanly without overwriting or concatenating bytes.
    fn supports_animation(&self) -> bool {
        false
    }
}

/// Recommended fast-path prefix length for magic-byte format detection.
///
/// 64 bytes identifies every web format and virtually all real `.avif` files
/// in a single read; multi-variant containers (`ftyp` > 64 B, TIFF IFD0 when
/// DNG/RAW are enabled, SVG when enabled) escalate selectively up to
/// [`RECOMMENDED_PEEK_BYTES`].
pub const FAST_PEEK_BYTES: usize = capabilities::FAST_SNIFF_BYTES;

/// Recommended maximum prefix length for deep format disambiguation and
/// dimension probing across all built-in formats in
/// [`zc::ImageFormatRegistry::common()`] (4096 B).
pub const RECOMMENDED_PEEK_BYTES: usize = zc::ImageFormat::RECOMMENDED_PROBE_BYTES;

/// Detect an image format from a prefix of raw bytes using
/// [`zc::ImageFormatRegistry::common()`].
///
/// Handles any slice length safely (including empty or short prefixes) and
/// uses curated priority ordering (AVIF before HEIC via full ISOBMFF
/// compatible brands; DNG before RAW before TIFF via overflow-checked IFD0
/// scanning).
pub fn detect_format(bytes: &[u8]) -> Option<zc::ImageFormat> {
    if capabilities::is_bigtiff_header(bytes) {
        return Some(zc::ImageFormat::Tiff);
    }
    if bytes.len() >= 4
        && bytes[0] == b'I'
        && bytes[1] == b'I'
        && bytes[2] == b'R'
        && bytes[3] == b'S'
    {
        return Some(zc::ImageFormat::Raw);
    }
    zc::ImageFormatRegistry::common().detect(bytes)
}

/// Lifecycle state of a codec slot inside [`CodecInstanceContainer`].
///
/// Unifies input/output lifecycle and `IoProxy` ownership into a single state
/// machine so illegal combinations (e.g. a decoder with a ready output buffer)
/// are unrepresentable, input decoding is strictly lazy (`DecoderPlaceholder`),
/// and `CodecInstanceContainer` stays compact inline inside `Context`.
///
/// ```text
/// Out: EncoderPlaceholder(IoProxy) ──write_frame()──→ Encoder(Box<dyn Encoder>)
///             │                                                │
///             │ take() / get_ptr()                             │ finalize_encoder()
///             ▼                                                ▼
///         EncoderTaken / EncoderLent(IoProxy) ◄────── EncoderReady(IoProxy)
///
/// In:  DecoderPlaceholder(IoProxy) ──ensure_decoder()──→ Decoder(Box<dyn Decoder>)
///                                          │
///                                          └──(post-consume err)──→ DecoderFailed(Box<FlowError>)
/// ```
/// Cached instantiated decoder paired with the identity and input byte length
/// needed to re-enforce live security policy (disabled decoders and
/// `max_input_file_bytes`) if a subsequent job or restriction tightens policy
/// on a previously probed `io_id`.
struct CachedDecoder {
    named: NamedDecoders,
    known_input_bytes: Option<u64>,
    decoder: Box<dyn Decoder>,
}

enum CodecState {
    EncoderPlaceholder(IoProxy),
    Encoder(Box<dyn Encoder>),
    /// Single-frame encoder that has already written frame 0; subsequent frames
    /// in a multi-frame graph return the cached result without modifying output.
    EncoderStillWritten(Box<dyn Encoder>, Box<s::EncodeResult>),
    EncoderReady(IoProxy),
    EncoderLent(IoProxy),
    EncoderTaken,
    /// Sticky terminal error state for an output slot whose encoder creation,
    /// frame write, or finalization failed. Subsequent `write_frame` /
    /// `take_output_buffer` / `output_buffer_raw_parts` return the original error
    /// instead of exposing partial bytes or `Transitioning`.
    EncoderFailed(Box<FlowError>),
    DecoderPlaceholder(IoProxy),
    Decoder(Box<CachedDecoder>),
    DecoderFailed(Box<FlowError>),
    /// Transient sentinel installed while moving owned state across a fallible
    /// or potentially unwinding codec call. If a panic unwinds mid-transition
    /// and is caught by a Rust caller, subsequent calls observe `InvalidState`
    /// instead of masquerading as `EncoderTaken`.
    Transitioning,
}

#[derive(PartialEq, Copy, Clone, Debug)]
pub enum NamedDecoders {
    #[cfg(feature = "zen-codecs")]
    ZenJpegDecoder,
    #[cfg(feature = "zen-codecs")]
    ZenWebPDecoder,
    #[cfg(feature = "gif")]
    ZenGifDecoder,
    #[cfg(feature = "zen-codecs")]
    ZenPngDecoder,
    #[cfg(feature = "zen-codecs")]
    ZenAvifDecoder,
    #[cfg(feature = "zen-codecs")]
    ZenJxlDecoder,
    #[cfg(feature = "bmp")]
    ZenBmpDecoder,
    #[cfg(feature = "tiff")]
    ZenTiffDecoder,
    #[cfg(feature = "ico")]
    ZenIcoDecoder,
    #[cfg(feature = "raw")]
    ZenDngDecoder,
    #[cfg(feature = "raw")]
    ZenRawDecoder,
    #[cfg(not(any(
        feature = "zen-codecs",
        feature = "bmp",
        feature = "gif",
        feature = "tiff",
        feature = "ico",
        feature = "raw"
    )))]
    #[doc(hidden)]
    None,
}

#[allow(clippy::derivable_impls)]
impl Default for NamedDecoders {
    fn default() -> Self {
        #[cfg(feature = "zen-codecs")]
        {
            NamedDecoders::ZenJpegDecoder
        }
        #[cfg(all(not(feature = "zen-codecs"), feature = "gif"))]
        {
            NamedDecoders::ZenGifDecoder
        }
        #[cfg(all(not(feature = "zen-codecs"), not(feature = "gif"), feature = "bmp"))]
        {
            NamedDecoders::ZenBmpDecoder
        }
        #[cfg(all(
            not(feature = "zen-codecs"),
            not(feature = "gif"),
            not(feature = "bmp"),
            feature = "tiff"
        ))]
        {
            NamedDecoders::ZenTiffDecoder
        }
        #[cfg(all(
            not(feature = "zen-codecs"),
            not(feature = "gif"),
            not(feature = "bmp"),
            not(feature = "tiff"),
            feature = "ico"
        ))]
        {
            NamedDecoders::ZenIcoDecoder
        }
        #[cfg(all(
            not(feature = "zen-codecs"),
            not(feature = "gif"),
            not(feature = "bmp"),
            not(feature = "tiff"),
            not(feature = "ico"),
            feature = "raw"
        ))]
        {
            NamedDecoders::ZenDngDecoder
        }
        #[cfg(not(any(
            feature = "zen-codecs",
            feature = "bmp",
            feature = "gif",
            feature = "tiff",
            feature = "ico",
            feature = "raw"
        )))]
        {
            NamedDecoders::None
        }
    }
}

impl NamedDecoders {
    /// Canonical `zencodec` format decoded by this implementation.
    pub fn zencodec_format(&self) -> zc::ImageFormat {
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenJpegDecoder => zc::ImageFormat::Jpeg,
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenWebPDecoder => zc::ImageFormat::WebP,
            #[cfg(feature = "gif")]
            NamedDecoders::ZenGifDecoder => zc::ImageFormat::Gif,
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenPngDecoder => zc::ImageFormat::Png,
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenAvifDecoder => zc::ImageFormat::Avif,
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenJxlDecoder => zc::ImageFormat::Jxl,
            #[cfg(feature = "bmp")]
            NamedDecoders::ZenBmpDecoder => zc::ImageFormat::Bmp,
            #[cfg(feature = "tiff")]
            NamedDecoders::ZenTiffDecoder => zc::ImageFormat::Tiff,
            #[cfg(feature = "ico")]
            NamedDecoders::ZenIcoDecoder => zc::ImageFormat::Ico,
            #[cfg(feature = "raw")]
            NamedDecoders::ZenDngDecoder => zc::ImageFormat::Dng,
            #[cfg(feature = "raw")]
            NamedDecoders::ZenRawDecoder => zc::ImageFormat::Raw,
            #[cfg(not(any(
                feature = "zen-codecs",
                feature = "bmp",
                feature = "gif",
                feature = "tiff",
                feature = "ico",
                feature = "raw"
            )))]
            NamedDecoders::None => zc::ImageFormat::Unknown,
        }
    }

    pub fn works_for_magic_bytes(&self, bytes: &[u8]) -> bool {
        let fmt = self.zencodec_format();
        fmt != zc::ImageFormat::Unknown && detect_format(bytes) == Some(fmt)
    }

    /// Lower-case name of the format this decoder reads (`jpeg`, `png`, ...).
    pub fn format_name(&self) -> &'static str {
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenJpegDecoder => "jpeg",
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenWebPDecoder => "webp",
            #[cfg(feature = "gif")]
            NamedDecoders::ZenGifDecoder => "gif",
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenPngDecoder => "png",
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenAvifDecoder => "avif",
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenJxlDecoder => "jxl",
            #[cfg(feature = "bmp")]
            NamedDecoders::ZenBmpDecoder => "bmp",
            #[cfg(feature = "tiff")]
            NamedDecoders::ZenTiffDecoder => "tiff",
            #[cfg(feature = "ico")]
            NamedDecoders::ZenIcoDecoder => "ico",
            #[cfg(feature = "raw")]
            NamedDecoders::ZenDngDecoder => "dng",
            #[cfg(feature = "raw")]
            NamedDecoders::ZenRawDecoder => "raw",
            #[cfg(not(any(
                feature = "zen-codecs",
                feature = "bmp",
                feature = "gif",
                feature = "tiff",
                feature = "ico",
                feature = "raw"
            )))]
            NamedDecoders::None => "none",
        }
    }

    /// Name of the implementation behind this decoder (`zenjpeg`, `zenpng`, ...).
    pub fn implementation_name(&self) -> &'static str {
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenJpegDecoder => "zenjpeg",
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenWebPDecoder => "zenwebp",
            #[cfg(feature = "gif")]
            NamedDecoders::ZenGifDecoder => "zengif",
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenPngDecoder => "zenpng",
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenAvifDecoder => "zenavif",
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenJxlDecoder => "zenjxl",
            #[cfg(feature = "bmp")]
            NamedDecoders::ZenBmpDecoder => "zenbitmaps",
            #[cfg(feature = "tiff")]
            NamedDecoders::ZenTiffDecoder => "zentiff",
            #[cfg(feature = "ico")]
            NamedDecoders::ZenIcoDecoder => "zenbitmaps",
            #[cfg(feature = "raw")]
            NamedDecoders::ZenDngDecoder | NamedDecoders::ZenRawDecoder => "zenraw",
            #[cfg(not(any(
                feature = "zen-codecs",
                feature = "bmp",
                feature = "gif",
                feature = "tiff",
                feature = "ico",
                feature = "raw"
            )))]
            NamedDecoders::None => "none",
        }
    }

    /// Backend family name (`zen` for the Pure safe-Rust zen codecs).
    pub fn backend_name(&self) -> &'static str {
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenJpegDecoder
            | NamedDecoders::ZenWebPDecoder
            | NamedDecoders::ZenPngDecoder
            | NamedDecoders::ZenAvifDecoder
            | NamedDecoders::ZenJxlDecoder => "zen",
            #[cfg(feature = "gif")]
            NamedDecoders::ZenGifDecoder => "zen",
            #[cfg(feature = "bmp")]
            NamedDecoders::ZenBmpDecoder => "zen",
            #[cfg(feature = "tiff")]
            NamedDecoders::ZenTiffDecoder => "zen",
            #[cfg(feature = "ico")]
            NamedDecoders::ZenIcoDecoder => "zen",
            #[cfg(feature = "raw")]
            NamedDecoders::ZenDngDecoder | NamedDecoders::ZenRawDecoder => "zen",
            #[cfg(not(any(
                feature = "zen-codecs",
                feature = "bmp",
                feature = "gif",
                feature = "tiff",
                feature = "ico",
                feature = "raw"
            )))]
            NamedDecoders::None => "none",
        }
    }

    pub fn create(&self, c: &Context, io: IoProxy, io_id: i32) -> Result<Box<dyn Decoder>> {
        return_if_cancelled!(c);
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenJpegDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_jpeg(c, io, io_id)?))
            }
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenWebPDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_webp(c, io, io_id)?))
            }
            #[cfg(feature = "gif")]
            NamedDecoders::ZenGifDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_gif(c, io, io_id)?))
            }
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenPngDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_png(c, io, io_id)?))
            }
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenAvifDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_avif(c, io, io_id)?))
            }
            #[cfg(feature = "zen-codecs")]
            NamedDecoders::ZenJxlDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_jxl(c, io, io_id)?))
            }
            #[cfg(feature = "bmp")]
            NamedDecoders::ZenBmpDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_bmp(c, io, io_id)?))
            }
            #[cfg(feature = "tiff")]
            NamedDecoders::ZenTiffDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_tiff(c, io, io_id)?))
            }
            #[cfg(feature = "ico")]
            NamedDecoders::ZenIcoDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_ico(c, io, io_id)?))
            }
            #[cfg(feature = "raw")]
            NamedDecoders::ZenDngDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_dng(c, io, io_id)?))
            }
            #[cfg(feature = "raw")]
            NamedDecoders::ZenRawDecoder => {
                Ok(Box::new(zen_decoder::ZenDecoder::create_raw(c, io, io_id)?))
            }
            #[cfg(not(any(
                feature = "zen-codecs",
                feature = "bmp",
                feature = "gif",
                feature = "tiff",
                feature = "ico",
                feature = "raw"
            )))]
            NamedDecoders::None => {
                let _ = (io, io_id);
                Err(nerror!(ErrorKind::NoEnabledDecoderFound, "No decoders compiled in"))
            }
        }
    }
}
#[derive(PartialEq, Copy, Clone, Debug)]
#[allow(clippy::enum_variant_names)]
pub enum NamedEncoders {
    #[cfg(feature = "zen-codecs")]
    ZenJpegEncoder,
    #[cfg(feature = "zen-codecs")]
    ZenWebPEncoder,
    #[cfg(feature = "gif")]
    ZenGifEncoder,
    #[cfg(feature = "zen-codecs")]
    ZenPngEncoder,
    #[cfg(feature = "zen-codecs")]
    ZenAvifEncoder,
    #[cfg(feature = "zen-codecs")]
    ZenJxlEncoder,
    #[cfg(feature = "zen-codecs")]
    ZenBmpEncoder,
    #[cfg(feature = "zen-codecs")]
    MozjpegRsEncoder,
    #[cfg(not(any(feature = "zen-codecs", feature = "gif")))]
    #[doc(hidden)]
    None,
}

#[allow(clippy::derivable_impls)]
impl Default for NamedEncoders {
    fn default() -> Self {
        #[cfg(feature = "zen-codecs")]
        {
            NamedEncoders::ZenPngEncoder
        }
        #[cfg(all(not(feature = "zen-codecs"), feature = "gif"))]
        {
            NamedEncoders::ZenGifEncoder
        }
        #[cfg(not(any(feature = "zen-codecs", feature = "gif")))]
        {
            NamedEncoders::None
        }
    }
}

impl NamedEncoders {
    /// Returns true if this encoder writes JPEG.
    pub fn is_jpeg(&self) -> bool {
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenJpegEncoder | NamedEncoders::MozjpegRsEncoder => true,
            _ => false,
        }
    }
    /// Returns true if this encoder writes PNG.
    pub fn is_png(&self) -> bool {
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenPngEncoder => true,
            _ => false,
        }
    }
    /// Returns true if this encoder writes WebP.
    pub fn is_webp(&self) -> bool {
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenWebPEncoder => true,
            _ => false,
        }
    }
    /// Returns true if this encoder writes GIF.
    pub fn is_gif(&self) -> bool {
        match self {
            #[cfg(feature = "gif")]
            NamedEncoders::ZenGifEncoder => true,
            _ => false,
        }
    }

    /// Canonical `zencodec` format written by this encoder.
    pub fn zencodec_format(&self) -> zc::ImageFormat {
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenJpegEncoder | NamedEncoders::MozjpegRsEncoder => {
                zc::ImageFormat::Jpeg
            }
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenPngEncoder => zc::ImageFormat::Png,
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenWebPEncoder => zc::ImageFormat::WebP,
            #[cfg(feature = "gif")]
            NamedEncoders::ZenGifEncoder => zc::ImageFormat::Gif,
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenAvifEncoder => zc::ImageFormat::Avif,
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenJxlEncoder => zc::ImageFormat::Jxl,
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenBmpEncoder => zc::ImageFormat::Bmp,
            #[cfg(not(any(feature = "zen-codecs", feature = "gif")))]
            NamedEncoders::None => zc::ImageFormat::Unknown,
        }
    }

    /// Canonical lowercase format name (`jpeg`, `png`, `webp`, ...).
    pub fn format_name(&self) -> &'static str {
        capabilities::format_name(self.zencodec_format())
    }

    /// Canonical codec implementation name (`zenjpeg`, `mozjpeg-rs`, `zenpng`, ...).
    pub fn implementation_name(&self) -> &'static str {
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenJpegEncoder => "zenjpeg",
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenWebPEncoder => "zenwebp",
            #[cfg(feature = "gif")]
            NamedEncoders::ZenGifEncoder => "zengif",
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenPngEncoder => "zenpng",
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenAvifEncoder => "zenavif",
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenJxlEncoder => "zenjxl",
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenBmpEncoder => "zenbitmaps",
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::MozjpegRsEncoder => "mozjpeg-rs",
            #[cfg(not(any(feature = "zen-codecs", feature = "gif")))]
            NamedEncoders::None => "none",
        }
    }

    /// Backend family name (`"zen"` for Pure safe-Rust zen encoders).
    pub fn backend_name(&self) -> &'static str {
        match self {
            #[cfg(feature = "zen-codecs")]
            NamedEncoders::ZenJpegEncoder
            | NamedEncoders::ZenWebPEncoder
            | NamedEncoders::ZenPngEncoder
            | NamedEncoders::ZenAvifEncoder
            | NamedEncoders::ZenJxlEncoder
            | NamedEncoders::ZenBmpEncoder
            | NamedEncoders::MozjpegRsEncoder => "zen",
            #[cfg(feature = "gif")]
            NamedEncoders::ZenGifEncoder => "zen",
            #[cfg(not(any(feature = "zen-codecs", feature = "gif")))]
            NamedEncoders::None => "none",
        }
    }

    /// Whether this encoder's output format has a reachable `v1` JSON output
    /// selector (`OutputImageFormat` or `EncoderPreset`).
    ///
    /// For example, `ZenBmpEncoder` is compiled internally, but `OutputImageFormat`
    /// and `EncoderPreset` have no BMP variant yet, so `v1/capabilities` excludes
    /// BMP from `can_encode` and `encoders` until a `v1` selector exists.
    pub fn is_v1_selectable(&self) -> bool {
        matches!(
            self.zencodec_format(),
            zc::ImageFormat::Jpeg
                | zc::ImageFormat::Png
                | zc::ImageFormat::Gif
                | zc::ImageFormat::WebP
                | zc::ImageFormat::Avif
                | zc::ImageFormat::Jxl
        )
    }
}

/// Inline capacity of both codec lists in [`EnabledCodecs`].
///
/// `EnabledCodecs` is stored inline in every `Context`, so using a fixed-capacity
/// stack-inline [`CodecList`] keeps both decoder and encoder lists stack-only (34 bytes
/// total, zero unsafe code, zero heap allocations) and keeps `ThreadSafeContext`
/// comfortably within its `<= 560` byte budget across all feature combinations.
const CODEC_LIST_INLINE: usize = 16;

/// Fixed-capacity, Pure safe-Rust stack-inline list for small `Copy + Default` items.
///
/// Replaces `tinyvec::ArrayVec` inside [`EnabledCodecs`] with a 1-byte length field
/// (`len: u8`), shrinking each 16-item codec list to 17 bytes (`EnabledCodecs` = 34 bytes).
#[derive(Clone)]
pub struct CodecList<T, const N: usize> {
    items: [T; N],
    len: u8,
}

impl<T: Copy + Default, const N: usize> CodecList<T, N> {
    pub const fn new_with(default: T) -> Self {
        assert!(N <= u8::MAX as usize, "CodecList capacity must fit in u8");
        Self { items: [default; N], len: 0 }
    }

    #[inline]
    pub fn as_slice(&self) -> &[T] {
        &self.items[..self.len as usize]
    }

    #[inline]
    pub fn push(&mut self, item: T) {
        let len = self.len as usize;
        assert!(len < N, "CodecList capacity ({N}) exceeded");
        self.items[len] = item;
        self.len = (len + 1) as u8;
    }

    #[inline]
    pub fn insert(&mut self, index: usize, item: T) {
        let len = self.len as usize;
        assert!(index <= len, "CodecList::insert index ({index}) > len ({len})");
        assert!(len < N, "CodecList capacity ({N}) exceeded");
        self.items.copy_within(index..len, index + 1);
        self.items[index] = item;
        self.len = (len + 1) as u8;
    }

    pub fn retain<F: FnMut(&T) -> bool>(&mut self, mut f: F) {
        let len = self.len as usize;
        let mut write = 0;
        for read in 0..len {
            if f(&self.items[read]) {
                self.items[write] = self.items[read];
                write += 1;
            }
        }
        self.len = write as u8;
    }

    #[inline]
    pub fn clear(&mut self) {
        self.len = 0;
    }
}

impl<T: Copy + Default, const N: usize> Default for CodecList<T, N> {
    fn default() -> Self {
        assert!(N <= u8::MAX as usize, "CodecList capacity must fit in u8");
        Self { items: [T::default(); N], len: 0 }
    }
}

impl<T: Copy + Default, const N: usize> std::ops::Deref for CodecList<T, N> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: Copy + Default, const N: usize> AsRef<[T]> for CodecList<T, N> {
    #[inline]
    fn as_ref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T: Copy + Default + std::fmt::Debug, const N: usize> std::fmt::Debug for CodecList<T, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.as_slice()).finish()
    }
}

impl<T: Copy + Default + PartialEq, const N: usize> PartialEq for CodecList<T, N> {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl<T: Copy + Default + Eq, const N: usize> Eq for CodecList<T, N> {}

impl<T: Copy + Default, const N: usize> FromIterator<T> for CodecList<T, N> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        let mut list = Self::default();
        for item in iter {
            list.push(item);
        }
        list
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EnabledCodecs {
    pub decoders: CodecList<NamedDecoders, CODEC_LIST_INLINE>,
    pub encoders: CodecList<NamedEncoders, CODEC_LIST_INLINE>,
}
impl Default for EnabledCodecs {
    fn default() -> Self {
        EnabledCodecs {
            decoders: [
                #[cfg(feature = "zen-codecs")]
                NamedDecoders::ZenJpegDecoder,
                #[cfg(feature = "zen-codecs")]
                NamedDecoders::ZenPngDecoder,
                #[cfg(feature = "zen-codecs")]
                NamedDecoders::ZenWebPDecoder,
                #[cfg(feature = "gif")]
                NamedDecoders::ZenGifDecoder,
                #[cfg(feature = "zen-codecs")]
                NamedDecoders::ZenAvifDecoder,
                #[cfg(feature = "zen-codecs")]
                NamedDecoders::ZenJxlDecoder,
                #[cfg(feature = "bmp")]
                NamedDecoders::ZenBmpDecoder,
                #[cfg(feature = "tiff")]
                NamedDecoders::ZenTiffDecoder,
                #[cfg(feature = "ico")]
                NamedDecoders::ZenIcoDecoder,
                #[cfg(feature = "raw")]
                NamedDecoders::ZenDngDecoder,
                #[cfg(feature = "raw")]
                NamedDecoders::ZenRawDecoder,
            ]
            .into_iter()
            .collect(),
            encoders: [
                #[cfg(feature = "gif")]
                NamedEncoders::ZenGifEncoder,
                #[cfg(feature = "zen-codecs")]
                NamedEncoders::ZenJpegEncoder,
                #[cfg(feature = "zen-codecs")]
                NamedEncoders::MozjpegRsEncoder,
                #[cfg(feature = "zen-codecs")]
                NamedEncoders::ZenWebPEncoder,
                #[cfg(feature = "zen-codecs")]
                NamedEncoders::ZenPngEncoder,
                #[cfg(feature = "zen-codecs")]
                NamedEncoders::ZenAvifEncoder,
                #[cfg(feature = "zen-codecs")]
                NamedEncoders::ZenJxlEncoder,
                #[cfg(feature = "zen-codecs")]
                NamedEncoders::ZenBmpEncoder,
            ]
            .into_iter()
            .collect(),
        }
    }
}

impl EnabledCodecs {
    /// The formats this codec set can decode, in decoder-preference order, with
    /// every enabled decoder per format. The first decoder listed for a format
    /// is the one `create_decoder_for_magic_bytes` will pick. Backs the
    /// `v1/schema/formats/v1/decodable` endpoint (issue #700).
    pub fn decodable_formats(&self) -> Vec<s::json_messages::DecodableFormat> {
        let mut formats: Vec<s::json_messages::DecodableFormat> = Vec::new();
        for decoder in self.decoders.iter() {
            let format = decoder.format_name();
            let entry = match formats.iter_mut().find(|f| f.format == format) {
                Some(existing) => existing,
                None => {
                    formats.push(s::json_messages::DecodableFormat {
                        format: format.to_owned(),
                        decoders: Vec::new(),
                    });
                    formats.last_mut().unwrap()
                }
            };
            entry.decoders.push(s::json_messages::FormatDecoder {
                name: decoder.implementation_name().to_owned(),
                backend: decoder.backend_name().to_owned(),
                preferred: entry.decoders.is_empty(),
            });
        }
        formats
    }

    pub fn prefer_decoder(&mut self, decoder: NamedDecoders) {
        self.decoders.retain(|item| item != &decoder);
        self.decoders.insert(0, decoder);
    }
    pub fn disable_decoder(&mut self, decoder: NamedDecoders) {
        self.decoders.retain(|item| item != &decoder);
    }
    pub fn prefer_encoder(&mut self, encoder: NamedEncoders) {
        self.encoders.retain(|item| item != &encoder);
        self.encoders.insert(0, encoder);
    }
    pub fn disable_encoder(&mut self, encoder: NamedEncoders) {
        self.encoders.retain(|item| item != &encoder);
    }
    /// Find the first enabled encoder matching a predicate on NamedEncoders.
    pub fn first_encoder<F>(&self, pred: F) -> Option<NamedEncoders>
    where
        F: Fn(NamedEncoders) -> bool,
    {
        self.encoders.iter().copied().find(|&e| pred(e))
    }

    /// Find a preferred encoder if enabled, else fall back to the first
    /// enabled encoder matching a predicate.
    pub fn preferred_or_first<F>(&self, preferred: NamedEncoders, pred: F) -> Option<NamedEncoders>
    where
        F: Fn(NamedEncoders) -> bool,
    {
        if self.encoders.contains(&preferred) {
            Some(preferred)
        } else {
            self.first_encoder(pred)
        }
    }
    /// Whether TIFF/DNG/RAW variant disambiguation is needed for any enabled decoder.
    pub(crate) fn needs_tiff_variant_disambiguation(&self) -> bool {
        self.decoders
            .iter()
            .any(|d| matches!(d.zencodec_format(), zc::ImageFormat::Dng | zc::ImageFormat::Raw))
    }

    /// Whether SVG detection is needed for any enabled decoder.
    pub(crate) fn needs_svg_detection(&self) -> bool {
        self.decoders.iter().any(|d| d.zencodec_format() == zc::ImageFormat::Svg)
    }

    /// Whether TGA heuristic detection is needed for any enabled decoder.
    pub(crate) fn needs_tga_detection(&self) -> bool {
        self.decoders.iter().any(|d| d.zencodec_format() == zc::ImageFormat::Tga)
    }

    /// Resolve a detected [`zc::ImageFormat`] against enabled decoders, attaching
    /// structured [`ErrorDetails`] without leaking other enabled/disabled codecs.
    pub(crate) fn find_decoder_for_format(
        &self,
        detected: zc::ImageFormat,
        restrictions: Option<&s::CodecRestrictions>,
    ) -> Result<NamedDecoders> {
        if let Some(&decoder) =
            self.decoders.iter().find(|decoder| decoder.zencodec_format() == detected)
        {
            return Ok(decoder);
        }
        let fmt_name = capabilities::format_name(detected);
        let reason = capabilities::classify_decode_denial(detected, restrictions);
        let details = s::json_messages::ErrorDetails::new(
            ErrorCategory::ImageMalformed.to_imageflow_category_code(),
        )
        .with_reason(reason)
        .with_format(fmt_name)
        .with_direction("decode");
        Err(nerror!(
            ErrorKind::NoEnabledDecoderFound,
            "Recognized {} input, but no ENABLED decoder is available for it",
            detected
        )
        .with_details(details))
    }

    /// Look up the highest-priority enabled decoder for `bytes` without
    /// consuming the `IoProxy`.
    pub fn find_decoder_for_magic_bytes(&self, bytes: &[u8]) -> Result<NamedDecoders> {
        self.find_decoder_for_magic_bytes_with_restrictions(bytes, None)
    }

    pub(crate) fn find_decoder_for_magic_bytes_with_restrictions(
        &self,
        bytes: &[u8],
        restrictions: Option<&s::CodecRestrictions>,
    ) -> Result<NamedDecoders> {
        let disambiguate = self.needs_tiff_variant_disambiguation();
        let allow_svg = self.needs_svg_detection();
        let allow_tga = self.needs_tga_detection();
        match capabilities::sniff_format_tiered(bytes, disambiguate, allow_svg, allow_tga) {
            capabilities::SniffOutcome::Detected(detected) => {
                self.find_decoder_for_format(detected, restrictions)
            }
            _ => {
                let preview = &bytes[..bytes.len().min(16)];
                Err(nerror!(
                    ErrorKind::NoEnabledDecoderFound,
                    "No ENABLED decoder found for file starting in {:X?} ({} bytes peeked)",
                    preview,
                    bytes.len()
                ))
            }
        }
    }

    pub fn create_decoder_for_magic_bytes(
        &self,
        bytes: &[u8],
        c: &Context,
        io: IoProxy,
        io_id: i32,
    ) -> Result<Box<dyn Decoder>> {
        let decoder = self.find_decoder_for_magic_bytes(bytes)?;
        decoder.create(c, io, io_id)
    }
}

/// Check `io`'s known byte length (if available) against `max_input_file_bytes`.
fn check_input_length(io: &mut IoProxy, max_bytes: Option<usize>) -> Result<()> {
    if let Some(limit) = max_bytes
        && let Some(len) = io.try_get_length()
        && len > limit as u64
    {
        let details = s::json_messages::ErrorDetails::new(
            ErrorCategory::ArgumentInvalid.to_imageflow_category_code(),
        )
        .with_reason("input_bytes_exceeded")
        .with_direction("decode")
        .with_limit_actual(limit as u64, len);
        return Err(nerror!(
            ErrorKind::SizeLimitExceeded,
            "Input stream is {} bytes, exceeding max_input_file_bytes of {} bytes",
            len,
            limit
        )
        .with_details(details));
    }
    Ok(())
}

// We need a rust-friendly codec instance, codec definition, and a way to wrap C codecs
pub struct CodecInstanceContainer {
    pub io_id: i32,
    state: CodecState,
}

impl CodecInstanceContainer {
    /// Return a mutable reference to an already-initialized decoder.
    ///
    /// Prefer [`Self::ensure_decoder`] at decode/info/tell entry points so lazy
    /// `DecoderPlaceholder` inputs are instantiated under the active job
    /// security policy.
    pub fn get_decoder(&mut self) -> Result<&mut dyn Decoder> {
        match self.state {
            CodecState::Decoder(ref mut d) => Ok(&mut *d.decoder),
            CodecState::DecoderFailed(ref err) => Err((**err).clone()),
            CodecState::Transitioning => Err(nerror!(
                ErrorKind::InvalidState,
                "Codec {} is in an invalid state after a failed or interrupted transition",
                self.io_id
            )),
            _ => Err(nerror!(ErrorKind::InvalidArgument, "Not a decoder")),
        }
    }

    /// Lazily sniff, instantiate, and initialize the input decoder under
    /// `c.current_security()`, then return it.
    ///
    /// No untrusted codec parsing runs until this method is reached (e.g.
    /// inside `v1/execute`, `v1/build`, `v1/get_image_info`, `v1/estimate`, or
    /// `v1/tell_decoder`), after per-job security has been installed.
    pub fn ensure_decoder(&mut self, c: &Context) -> Result<&mut dyn Decoder> {
        return_if_cancelled!(c);
        if matches!(self.state, CodecState::DecoderPlaceholder(_)) {
            let mut io = match std::mem::replace(&mut self.state, CodecState::Transitioning) {
                CodecState::DecoderPlaceholder(io) => io,
                _ => unreachable!(),
            };

            // Enforce active job `max_input_file_bytes` before sniffing or
            // handing any bytes to a codec.
            if let Err(err) = check_input_length(&mut io, c.current_security().max_input_file_bytes)
            {
                self.state = CodecState::DecoderPlaceholder(io);
                return Err(err.track());
            }

            // Two-tier magic-byte sniff: always inspect at most FAST_PEEK_BYTES
            // (64 B) first so classic web formats and real `.avif` files never
            // pay a 4 KB read; only read deeper when an ambiguous container
            // (oversized `ftyp`, or TIFF IFD0 when DNG/RAW is enabled) needs it.
            let effective_codecs = c.effective_codecs();
            let restrictions = c.current_security().codec_restrictions.as_deref();
            let disambiguate = effective_codecs.needs_tiff_variant_disambiguation();
            let allow_svg = effective_codecs.needs_svg_detection();
            let allow_tga = effective_codecs.needs_tga_detection();

            let chosen = if let Some(all) = io.try_peek_all() {
                let fast = &all[..all.len().min(FAST_PEEK_BYTES)];
                match capabilities::sniff_format_tiered(fast, disambiguate, allow_svg, allow_tga) {
                    capabilities::SniffOutcome::Detected(mut fmt) => {
                        if disambiguate
                            && fmt == zc::ImageFormat::Tiff
                            && let Some((be, off)) = capabilities::tiff_ifd0_offset(fast)
                            && off >= fast.len() as u64
                            && let Ok(off_usize) = usize::try_from(off)
                            && off_usize < all.len()
                        {
                            let end = off_usize
                                .saturating_add(capabilities::DEEP_TIFF_SNIFF_BYTES)
                                .min(all.len());
                            fmt = capabilities::sniff_tiff_ifd0_entries(be, &all[off_usize..end]);
                        }
                        effective_codecs.find_decoder_for_format(fmt, restrictions)
                    }
                    capabilities::SniffOutcome::NeedsMoreBytes { recommended_bytes, .. } => {
                        let deep_len = recommended_bytes.min(RECOMMENDED_PEEK_BYTES).min(all.len());
                        effective_codecs.find_decoder_for_magic_bytes_with_restrictions(
                            &all[..deep_len],
                            restrictions,
                        )
                    }
                    capabilities::SniffOutcome::Unknown => effective_codecs
                        .find_decoder_for_magic_bytes_with_restrictions(fast, restrictions),
                }
            } else {
                let mut fast_buf = [0u8; FAST_PEEK_BYTES];
                match io.read_maximally(&mut fast_buf) {
                    Ok(n) => {
                        let outcome = capabilities::sniff_format_tiered(
                            &fast_buf[..n],
                            disambiguate,
                            allow_svg,
                            allow_tga,
                        );
                        let res = match outcome {
                            capabilities::SniffOutcome::Detected(mut fmt) => {
                                if disambiguate
                                    && fmt == zc::ImageFormat::Tiff
                                    && let Some((be, off)) =
                                        capabilities::tiff_ifd0_offset(&fast_buf[..n])
                                    && off >= n as u64
                                    && io.seek(io::SeekFrom::Start(off)).is_ok()
                                {
                                    let mut ifd_buf =
                                        vec![0u8; capabilities::DEEP_TIFF_SNIFF_BYTES];
                                    if let Ok(m) = io.read_maximally(&mut ifd_buf)
                                        && m >= 2
                                    {
                                        fmt = capabilities::sniff_tiff_ifd0_entries(
                                            be,
                                            &ifd_buf[..m],
                                        );
                                    }
                                }
                                effective_codecs.find_decoder_for_format(fmt, restrictions)
                            }
                            capabilities::SniffOutcome::NeedsMoreBytes {
                                recommended_bytes,
                                ..
                            } if n == FAST_PEEK_BYTES => {
                                let target = recommended_bytes.min(RECOMMENDED_PEEK_BYTES);
                                let mut deep_buf = vec![0u8; target];
                                deep_buf[..n].copy_from_slice(&fast_buf[..n]);
                                match io.read_maximally(&mut deep_buf[n..]) {
                                    Ok(extra) => effective_codecs
                                        .find_decoder_for_magic_bytes_with_restrictions(
                                            &deep_buf[..n + extra],
                                            restrictions,
                                        ),
                                    Err(e) => Err(FlowError::from_decoder(e).track()),
                                }
                            }
                            _ => effective_codecs.find_decoder_for_magic_bytes_with_restrictions(
                                &fast_buf[..n],
                                restrictions,
                            ),
                        };
                        if let Err(e) = io.seek(io::SeekFrom::Start(0)) {
                            self.state = CodecState::DecoderPlaceholder(io);
                            return Err(FlowError::from_decoder(e).track());
                        }
                        res
                    }
                    Err(e) => {
                        self.state = CodecState::DecoderPlaceholder(io);
                        return Err(FlowError::from_decoder(e).track());
                    }
                }
            };

            let named = match chosen {
                Ok(named) => named,
                Err(err) => {
                    // Restore placeholder so repeated callers see the exact
                    // same failure (and a later context config change can retry).
                    self.state = CodecState::DecoderPlaceholder(io);
                    return Err(err.track());
                }
            };

            let known_input_bytes = io.try_get_length();

            let mut decoder = match named.create(c, io, self.io_id) {
                Ok(decoder) => decoder,
                Err(err) => {
                    let err = err.track();
                    if !err.kind.is_oom() {
                        self.state = CodecState::DecoderFailed(Box::new(err.clone()));
                    }
                    return Err(err);
                }
            };

            if let Err(err) = decoder.initialize(c) {
                let err = err.track();
                if !err.kind.is_oom() {
                    self.state = CodecState::DecoderFailed(Box::new(err.clone()));
                }
                return Err(err);
            }

            self.state =
                CodecState::Decoder(Box::new(CachedDecoder { named, known_input_bytes, decoder }));
        }

        match self.state {
            CodecState::Decoder(ref mut cached) => {
                // Re-enforce live security policy even for already-probed inputs
                // so a later restriction or tighter per-job limit cannot be
                // bypassed by caching a decoder before policy tightening.
                if let Some(limit) = c.current_security().max_input_file_bytes
                    && let Some(len) = cached.known_input_bytes
                    && len > limit as u64
                {
                    let details = s::json_messages::ErrorDetails::new(
                        ErrorCategory::ArgumentInvalid.to_imageflow_category_code(),
                    )
                    .with_reason("input_bytes_exceeded")
                    .with_direction("decode")
                    .with_limit_actual(limit as u64, len);
                    return Err(nerror!(
                        ErrorKind::SizeLimitExceeded,
                        "Input stream is {} bytes, exceeding max_input_file_bytes of {} bytes",
                        len,
                        limit
                    )
                    .with_details(details));
                }
                let effective = c.effective_codecs();
                if !effective.decoders.contains(&cached.named) {
                    let fmt = cached.named.zencodec_format();
                    let fmt_name = capabilities::format_name(fmt);
                    let restrictions = c.current_security().codec_restrictions.as_deref();
                    let reason = capabilities::classify_decode_denial(fmt, restrictions);
                    let mut details = s::json_messages::ErrorDetails::new(
                        ErrorCategory::ImageMalformed.to_imageflow_category_code(),
                    )
                    .with_reason(reason)
                    .with_format(fmt_name)
                    .with_direction("decode");
                    if reason == "codec_denied" {
                        details = details.with_codec(cached.named.implementation_name());
                    }
                    return Err(nerror!(
                        ErrorKind::NoEnabledDecoderFound,
                        "Recognized {} input, but no ENABLED decoder is available for it",
                        fmt
                    )
                    .with_details(details));
                }
                Ok(&mut *cached.decoder)
            }
            CodecState::DecoderFailed(ref err) => Err((**err).clone()),
            CodecState::Transitioning => Err(nerror!(
                ErrorKind::InvalidState,
                "Codec {} is in an invalid state after a failed or interrupted transition",
                self.io_id
            )),
            _ => Err(nerror!(ErrorKind::InvalidArgument, "Not a decoder")),
        }
    }

    pub fn create(
        c: &Context,
        mut io: IoProxy,
        io_id: i32,
        direction: IoDirection,
    ) -> Result<CodecInstanceContainer> {
        if direction == IoDirection::Out {
            Ok(CodecInstanceContainer { io_id, state: CodecState::EncoderPlaceholder(io) })
        } else {
            // Reject inputs that already violate the current context/trusted
            // ceiling immediately; per-job tightening is re-checked lazily in
            // `ensure_decoder` without running any codec parser here.
            check_input_length(&mut io, c.current_security().max_input_file_bytes)
                .map_err(|e| e.track())?;
            Ok(CodecInstanceContainer { io_id, state: CodecState::DecoderPlaceholder(io) })
        }
    }
}

impl CodecInstanceContainer {
    pub fn write_frame(
        &mut self,
        c: &Context,
        preset: &s::EncoderPreset,
        bitmap_key: BitmapKey,
        decoder_io_ids: &[i32],
    ) -> Result<s::EncodeResult> {
        // Pick encoder
        if matches!(self.state, CodecState::EncoderPlaceholder(_)) {
            let io = match std::mem::replace(&mut self.state, CodecState::Transitioning) {
                CodecState::EncoderPlaceholder(io) => io,
                _ => unreachable!(),
            };
            let encoder = match auto::create_encoder(c, io, preset, bitmap_key, decoder_io_ids) {
                Ok(encoder) => encoder,
                Err(err) => {
                    if err.kind.is_oom() {
                        return Err(err);
                    }
                    let err = capabilities::enrich_encode_denied_error(c, preset, err).track();
                    self.state = CodecState::EncoderFailed(Box::new(err.clone()));
                    return Err(err);
                }
            };

            self.state = CodecState::Encoder(encoder);
        }

        let mut still_finished: Option<s::EncodeResult> = None;
        let write_outcome = match self.state {
            CodecState::Encoder(ref mut e) => {
                let anim = e.supports_animation();
                match e
                    .write_frame(c, preset, bitmap_key, decoder_io_ids)
                    .map_err(|e| e.track())
                {
                    Err(e) => Err(e),
                    Ok(result) => match result.bytes {
                        s::ResultBytes::Elsewhere => {
                            if !anim {
                                still_finished = Some(result.clone());
                            }
                            Ok(result)
                        }
                        other => Err(nerror!(
                            ErrorKind::InternalError,
                            "Encoders must return s::ResultBytes::Elsewhere and write to their owned IO. Found {:?}",
                            other
                        )),
                    },
                }
            }
            CodecState::EncoderStillWritten(_, ref cached) => return Ok((**cached).clone()),
            CodecState::EncoderFailed(ref err) => return Err((**err).clone()),
            CodecState::EncoderPlaceholder(_) => {
                return Err(nerror!(
                    ErrorKind::InvalidState,
                    "Encoder {} wasn't created somehow",
                    self.io_id
                ));
            }
            CodecState::Transitioning => {
                return Err(nerror!(
                    ErrorKind::InvalidState,
                    "Codec {} is in an invalid state after a failed or interrupted transition",
                    self.io_id
                ));
            }
            CodecState::EncoderReady(_) | CodecState::EncoderLent(_) | CodecState::EncoderTaken => {
                return Err(nerror!(
                    ErrorKind::InvalidState,
                    "Encoder {} has already been finalized",
                    self.io_id
                ));
            }
            CodecState::DecoderPlaceholder(_)
            | CodecState::Decoder(_)
            | CodecState::DecoderFailed(_) => return Err(unimpl!()),
        };

        if let Err(ref err) = write_outcome {
            if !err.kind.is_oom() {
                self.state = CodecState::EncoderFailed(Box::new(err.clone()));
            } else {
                self.state = CodecState::Transitioning;
            }
        } else if let Some(cached) = still_finished
            && let CodecState::Encoder(encoder) =
                std::mem::replace(&mut self.state, CodecState::Transitioning)
        {
            self.state = CodecState::EncoderStillWritten(encoder, Box::new(cached));
        }
        write_outcome
    }

    /// Whether this slot currently holds an unfinalized active encoder.
    pub(crate) fn has_active_encoder(&self) -> bool {
        matches!(self.state, CodecState::Encoder(_) | CodecState::EncoderStillWritten(_, _))
    }

    /// Finalize the encoder (if active), reclaiming the IoProxy into `EncoderReady`.
    /// After this call, the encoder is consumed and no more frames can be written.
    /// This must be called before reading the output buffer, since some encoders
    /// (e.g., GIF, WebP) write trailing data when finalized.
    pub(crate) fn finalize_encoder(&mut self) -> Result<()> {
        if let CodecState::EncoderFailed(ref err) = self.state {
            return Err((**err).clone());
        }
        if matches!(self.state, CodecState::Transitioning) {
            return Err(nerror!(
                ErrorKind::InvalidState,
                "Codec {} is in an invalid state after a failed or interrupted transition",
                self.io_id
            ));
        }
        if matches!(self.state, CodecState::Encoder(_) | CodecState::EncoderStillWritten(_, _)) {
            let encoder = match std::mem::replace(&mut self.state, CodecState::Transitioning) {
                CodecState::Encoder(encoder) | CodecState::EncoderStillWritten(encoder, _) => {
                    encoder
                }
                _ => unreachable!(),
            };
            let mut io = match encoder.into_io() {
                Ok(io) => io,
                Err(err) => {
                    if err.kind.is_oom() {
                        return Err(err);
                    }
                    let err = err.track();
                    self.state = CodecState::EncoderFailed(Box::new(err.clone()));
                    return Err(err);
                }
            };
            use std::io::Write;
            if let Err(err) = io.flush() {
                let err = FlowError::from_encoder(err).track();
                if !err.kind.is_oom() {
                    self.state = CodecState::EncoderFailed(Box::new(err.clone()));
                }
                return Err(err);
            }
            self.state = CodecState::EncoderReady(io);
        }
        Ok(())
    }

    /// Finalize the encoder and move the output buffer out as an owned `Vec<u8>`.
    /// After this call, the buffer is gone — further access will error.
    pub fn take_output_buffer(&mut self) -> Result<Vec<u8>> {
        self.finalize_encoder().map_err(|e| e.track())?;
        // Check for forbidden states before committing the replace,
        // so we don't destroy a Lent IoProxy (which would dangle the raw pointer).
        match self.state {
            CodecState::EncoderLent(_) => {
                return Err(nerror!(
                    ErrorKind::InvalidArgument,
                    "Cannot take output buffer for io_id {}: a raw pointer was already lent out",
                    self.io_id
                ));
            }
            CodecState::EncoderTaken => {
                return Err(nerror!(
                    ErrorKind::InvalidArgument,
                    "Output buffer for io_id {} has already been taken",
                    self.io_id
                ));
            }
            CodecState::EncoderFailed(ref err) => {
                return Err((**err).clone());
            }
            CodecState::Transitioning => {
                return Err(nerror!(
                    ErrorKind::InvalidState,
                    "Codec {} is in an invalid state after a failed or interrupted transition",
                    self.io_id
                ));
            }
            CodecState::Encoder(_)
            | CodecState::EncoderStillWritten(_, _)
            | CodecState::DecoderPlaceholder(_)
            | CodecState::Decoder(_)
            | CodecState::DecoderFailed(_) => {
                return Err(nerror!(
                    ErrorKind::InvalidArgument,
                    "io_id {} is not an output buffer",
                    self.io_id
                ));
            }
            CodecState::EncoderPlaceholder(_) | CodecState::EncoderReady(_) => {}
        }
        // Only EncoderPlaceholder / EncoderReady reach here — safe to replace with Taken.
        match std::mem::replace(&mut self.state, CodecState::EncoderTaken) {
            CodecState::EncoderPlaceholder(io) | CodecState::EncoderReady(io) => {
                io.into_output_vec().map_err(|e| e.track())
            }
            _ => unreachable!(),
        }
    }

    /// Finalize the encoder and return raw pointer + length to the output buffer.
    /// Transitions to `EncoderLent` state — the IoProxy is kept alive but `take()` is blocked.
    /// Idempotent: calling again on a `Lent` buffer returns the same pointer.
    ///
    /// The returned pointer is valid as long as this `CodecInstanceContainer` is alive
    /// and the buffer is not taken. Caller must ensure no mutable access occurs
    /// when dereferencing the pointer.
    pub fn output_buffer_raw_parts(&mut self) -> Result<(*const u8, usize)> {
        self.finalize_encoder().map_err(|e| e.track())?;
        match self.state {
            CodecState::EncoderPlaceholder(ref io) | CodecState::EncoderReady(ref io) => {
                // Validate that this IoProxy backs a memory buffer before moving
                // state, so a non-buffer output (e.g. file) is not lost on error.
                let _ = io.output_buffer_raw_parts().map_err(|e| e.track())?;
                let io = match std::mem::replace(&mut self.state, CodecState::Transitioning) {
                    CodecState::EncoderPlaceholder(io) | CodecState::EncoderReady(io) => io,
                    _ => unreachable!(),
                };
                // Install EncoderLent BEFORE deriving the returned pointer so
                // the IoProxy never moves after the pointer is lent out.
                self.state = CodecState::EncoderLent(io);
                match self.state {
                    CodecState::EncoderLent(ref io) => {
                        io.output_buffer_raw_parts().map_err(|e| e.track())
                    }
                    _ => unreachable!(),
                }
            }
            CodecState::EncoderLent(ref io) => io.output_buffer_raw_parts().map_err(|e| e.track()),
            CodecState::EncoderTaken => Err(nerror!(
                ErrorKind::InvalidArgument,
                "Output buffer for io_id {} has already been taken",
                self.io_id
            )),
            CodecState::EncoderFailed(ref err) => Err((**err).clone()),
            CodecState::Transitioning => Err(nerror!(
                ErrorKind::InvalidState,
                "Codec {} is in an invalid state after a failed or interrupted transition",
                self.io_id
            )),
            CodecState::Encoder(_)
            | CodecState::EncoderStillWritten(_, _)
            | CodecState::DecoderPlaceholder(_)
            | CodecState::Decoder(_)
            | CodecState::DecoderFailed(_) => Err(nerror!(
                ErrorKind::InvalidArgument,
                "io_id {} is not an output buffer",
                self.io_id
            )),
        }
    }
}

#[cfg(test)]
mod enabled_codecs_size_tests {
    use super::*;
    use std::mem::size_of;

    /// `EnabledCodecs` lives inline in `Context`, and every context builds one,
    /// so a list that spills costs a heap allocation per context that
    /// `Context::calculate_heap_allocations` does not model. With
    /// [`CodecList`] and `CODEC_LIST_INLINE = 16`, both the decoder and
    /// encoder lists fit inline without heap allocations in every feature
    /// configuration.
    #[test]
    fn enabled_codecs_fit_inline_in_all_builds() {
        let codecs = EnabledCodecs::default();
        assert!(
            codecs.decoders.len() <= CODEC_LIST_INLINE,
            "{} decoders exceed inline capacity {}",
            codecs.decoders.len(),
            CODEC_LIST_INLINE
        );
        assert!(
            codecs.encoders.len() <= CODEC_LIST_INLINE,
            "{} encoders exceed inline capacity {}",
            codecs.encoders.len(),
            CODEC_LIST_INLINE
        );
    }

    /// Pins the inline [`CodecList`] layout for [`EnabledCodecs`].
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn enabled_codecs_inline_layout_stays_compact() {
        assert_eq!(1, size_of::<NamedDecoders>());
        assert_eq!(1, size_of::<NamedEncoders>());
        assert_eq!(
            2 * size_of::<CodecList<NamedDecoders, CODEC_LIST_INLINE>>(),
            size_of::<EnabledCodecs>()
        );
        assert!(
            size_of::<EnabledCodecs>() <= 36,
            "EnabledCodecs grew to {} bytes",
            size_of::<EnabledCodecs>()
        );
    }

    #[test]
    fn detect_format_distinguishes_isobmff_heic_from_avif_beyond_12_bytes() {
        // ftypmif1 box with compatible brands ["miaf", "heic"] (brand at bytes 20..24)
        let mut heic = Vec::new();
        heic.extend_from_slice(&24u32.to_be_bytes());
        heic.extend_from_slice(b"ftyp");
        heic.extend_from_slice(b"mif1");
        heic.extend_from_slice(&0u32.to_be_bytes()); // minor_version
        heic.extend_from_slice(b"miaf");
        heic.extend_from_slice(b"heic");
        assert_eq!(detect_format(&heic), Some(zc::ImageFormat::Heic));

        // Previously ZenAvifDecoder matched any ftypmif1 and falsely stole HEIC inputs.
        #[cfg(feature = "zen-codecs")]
        assert!(!NamedDecoders::ZenAvifDecoder.works_for_magic_bytes(&heic));

        // ftypmif1 box with compatible brand "avif" past byte 12 (at bytes 20..24)
        let mut avif = Vec::new();
        avif.extend_from_slice(&24u32.to_be_bytes());
        avif.extend_from_slice(b"ftyp");
        avif.extend_from_slice(b"mif1");
        avif.extend_from_slice(&0u32.to_be_bytes());
        avif.extend_from_slice(b"miaf");
        avif.extend_from_slice(b"avif");
        assert_eq!(detect_format(&avif), Some(zc::ImageFormat::Avif));

        #[cfg(feature = "zen-codecs")]
        {
            assert!(NamedDecoders::ZenAvifDecoder.works_for_magic_bytes(&avif));
            let codecs = EnabledCodecs::default();
            assert_eq!(
                codecs.find_decoder_for_magic_bytes(&avif).unwrap(),
                NamedDecoders::ZenAvifDecoder
            );
            let heic_err = codecs
                .find_decoder_for_magic_bytes(&heic)
                .expect_err("HEIC must not route to ZenAvifDecoder");
            assert_eq!(heic_err.kind, ErrorKind::NoEnabledDecoderFound);
            assert!(
                heic_err.message.contains("HEIC"),
                "expected recognized HEIC message, got: {}",
                heic_err.message
            );
        }
    }

    #[test]
    fn detect_format_handles_short_and_empty_slices_safely() {
        assert_eq!(detect_format(&[]), None);
        assert_eq!(detect_format(&[0xFF]), None);
        assert_eq!(detect_format(&[0xFF, 0xD8]), None);
        assert_eq!(detect_format(&[0xFF, 0xD8, 0xFF]), Some(zc::ImageFormat::Jpeg));
        assert_eq!(detect_format(b"BM"), Some(zc::ImageFormat::Bmp));
        assert_eq!(detect_format(&[0xFF, 0x0A]), Some(zc::ImageFormat::Jxl));
        assert_eq!(detect_format(b"RIFF\x00\x00\x00\x00WEB"), None);
        assert_eq!(detect_format(b"RIFF\x00\x00\x00\x00WEBP"), Some(zc::ImageFormat::WebP));
    }

    #[cfg(all(feature = "tiff", feature = "raw"))]
    #[test]
    fn tiff_and_raw_enable_two_tier_disambiguation_and_route_distinctly() {
        let codecs = EnabledCodecs::default();
        assert!(codecs.needs_tiff_variant_disambiguation());
        let make_ifd0 = |tags: &[u16]| {
            let mut buf = vec![0u8; 8 + 2 + tags.len() * 12 + 4];
            buf[0..4].copy_from_slice(&[b'I', b'I', 42, 0]);
            buf[4..8].copy_from_slice(&8u32.to_le_bytes());
            buf[8..10].copy_from_slice(&(tags.len() as u16).to_le_bytes());
            for (i, &tag) in tags.iter().enumerate() {
                let e = 10 + i * 12;
                buf[e..e + 2].copy_from_slice(&tag.to_le_bytes());
            }
            buf
        };
        assert_eq!(
            codecs.find_decoder_for_magic_bytes(&make_ifd0(&[0x0100, 0x0101])).unwrap(),
            NamedDecoders::ZenTiffDecoder
        );
        assert_eq!(
            codecs.find_decoder_for_magic_bytes(&make_ifd0(&[0x0100, 0x014A, 0xC612])).unwrap(),
            NamedDecoders::ZenDngDecoder
        );
        assert_eq!(
            codecs.find_decoder_for_magic_bytes(&make_ifd0(&[0x0100, 0x014A])).unwrap(),
            NamedDecoders::ZenRawDecoder
        );
    }

    #[test]
    fn transitioning_state_reports_invalid_state_everywhere() {
        let ctx = Context::create().unwrap();
        let mut slot = CodecInstanceContainer { io_id: 99, state: CodecState::Transitioning };

        assert_eq!(slot.get_decoder().err().unwrap().kind, ErrorKind::InvalidState);
        assert_eq!(slot.ensure_decoder(&ctx).err().unwrap().kind, ErrorKind::InvalidState);
        assert_eq!(slot.finalize_encoder().err().unwrap().kind, ErrorKind::InvalidState);
        assert_eq!(slot.take_output_buffer().err().unwrap().kind, ErrorKind::InvalidState);
        assert_eq!(slot.output_buffer_raw_parts().err().unwrap().kind, ErrorKind::InvalidState);
    }

    #[test]
    fn cached_decoder_reenforces_disabled_decoder_and_input_byte_limit() {
        // Minimal 1x1 GIF89a (35 bytes) — available in both zen-codecs and c-codecs builds.
        let gif_bytes: Vec<u8> = vec![
            0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00,
            0x00, 0x00, 0xFF, 0xFF, 0xFF, 0x2C, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00,
            0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3B,
        ];
        let mut ctx = Context::create().unwrap();
        ctx.add_input_vector(0, gif_bytes).unwrap();

        // First probe instantiates and caches the decoder under default policy.
        let info = ctx.get_unscaled_rotated_image_info(0).unwrap();
        assert_eq!((info.image_width, info.image_height), (1, 1));

        // Tightening max_input_file_bytes below 35 bytes must reject reuse of
        // the already-cached decoder with structured ErrorDetails.
        ctx.security.max_input_file_bytes = Some(10);
        let err = ctx.get_unscaled_rotated_image_info(0).unwrap_err();
        assert_eq!(err.kind, ErrorKind::SizeLimitExceeded);
        let details = err.to_error_details();
        assert_eq!(details.reason.as_deref(), Some("input_bytes_exceeded"));
        assert_eq!(details.direction.as_deref(), Some("decode"));
        assert_eq!(details.limit, Some(10));
        assert_eq!(details.actual, Some(35));

        // Restoring byte limit allows reuse again...
        ctx.security.max_input_file_bytes = Some(1024);
        assert!(ctx.get_unscaled_rotated_image_info(0).is_ok());

        // ...while restricting via v1/context/restrict_security must reject
        // cached reuse immediately with reason="format_denied" + format="gif".
        let req = serde_json::json!({
            "security": {
                "codec_restrictions": {
                    "decode_formats": { "deny": ["gif"] }
                }
            }
        });
        let (resp, res) =
            ctx.message("v1/context/restrict_security", &serde_json::to_vec(&req).unwrap());
        assert!(res.is_ok(), "restrict_security failed: {:?}", resp);
        let (info_resp, info_res) = ctx.message("v1/get_image_info", br#"{"io_id":0}"#);
        assert!(info_res.is_err());
        let parsed: serde_json::Value = serde_json::from_slice(&info_resp.response_json).unwrap();
        assert_eq!(parsed["error_details"]["reason"], "format_denied");
        assert_eq!(parsed["error_details"]["format"], "gif");
        assert_eq!(parsed["error_details"]["direction"], "decode");
    }

    #[test]
    fn write_frame_error_transitions_slot_to_encoder_failed() {
        struct FailingFrameEncoder {
            io: IoProxy,
        }
        impl Encoder for FailingFrameEncoder {
            fn write_frame(
                &mut self,
                _c: &Context,
                _preset: &s::EncoderPreset,
                _bitmap_key: BitmapKey,
                _decoder_io_ids: &[i32],
            ) -> Result<s::EncodeResult> {
                use std::io::Write;
                self.io.write_all(b"partial-prefix").unwrap();
                Err(nerror!(ErrorKind::ImageEncodingError, "simulated frame write failure"))
            }
            fn into_io(self: Box<Self>) -> Result<IoProxy> {
                Ok(self.io)
            }
        }

        let ctx = Context::create().unwrap();
        let io = IoProxy::create_output_buffer(&ctx, 77).unwrap();
        let mut slot = CodecInstanceContainer {
            io_id: 77,
            state: CodecState::Encoder(Box::new(FailingFrameEncoder { io })),
        };
        let preset = s::EncoderPreset::Lodepng { maximum_deflate: Some(false) };

        let err = slot.write_frame(&ctx, &preset, BitmapKey::default(), &[]).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ImageEncodingError);
        assert!(matches!(slot.state, CodecState::EncoderFailed(_)));

        // Neither output accessor may expose the partial prefix after a frame failure.
        assert_eq!(slot.output_buffer_raw_parts().unwrap_err().kind, ErrorKind::ImageEncodingError);
        assert_eq!(slot.take_output_buffer().unwrap_err().kind, ErrorKind::ImageEncodingError);
    }

    #[cfg(feature = "zen-codecs")]
    #[test]
    fn write_png_roundtrips_opaque_alpha_and_gray_bitmaps() {
        use crate::graphics::bitmaps::{Bitmap, BitmapCompositing};
        let pid = std::process::id();
        let dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();

        // 4bpp opaque -> RGBX8 zero-copy -> 24-bit RGB PNG (IHDR color type 2)
        // Use 20x20 (>256 distinct non-gray colors) so zenpng doesn't auto-reduce to indexed/gray.
        let mut b_opaque =
            Bitmap::create_u8(20, 20, s::PixelLayout::RGBA, false, BitmapCompositing::ReplaceSelf)
                .unwrap();
        for (y, row) in b_opaque.rows_mut().enumerate() {
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *px = [(x * 12) as u8, (y * 12) as u8, ((x + y) * 6 + 17) as u8, 0];
            }
        }
        let p_opaque = dir.join(format!("imageflow_write_png_opaque_{pid}.png"));
        super::write_png(&p_opaque, &b_opaque).unwrap();
        let bytes = std::fs::read(&p_opaque).unwrap();
        let _ = std::fs::remove_file(&p_opaque);
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(bytes[25], 2, "opaque 4bpp bitmap should write RGB PNG (color type 2)");

        // 4bpp with meaningful alpha -> RGBA8 zero-copy -> 32-bit RGBA PNG (color type 6)
        let mut b_alpha =
            Bitmap::create_u8(20, 20, s::PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf)
                .unwrap();
        for (y, row) in b_alpha.rows_mut().enumerate() {
            for (x, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                *px = [(x * 12) as u8, (y * 12) as u8, ((x + y) * 6 + 17) as u8, 128];
            }
        }
        let p_alpha = dir.join(format!("imageflow_write_png_alpha_{pid}.png"));
        super::write_png(&p_alpha, &b_alpha).unwrap();
        let bytes = std::fs::read(&p_alpha).unwrap();
        let _ = std::fs::remove_file(&p_alpha);
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(bytes[25], 6, "alpha 4bpp bitmap should write RGBA PNG (color type 6)");

        // 1bpp grayscale -> GRAY8 zero-copy -> Grayscale PNG (color type 0)
        let b_gray =
            Bitmap::create_u8(8, 6, s::PixelLayout::Gray, false, BitmapCompositing::ReplaceSelf)
                .unwrap();
        let p_gray = dir.join(format!("imageflow_write_png_gray_{pid}.png"));
        super::write_png(&p_gray, &b_gray).unwrap();
        let bytes = std::fs::read(&p_gray).unwrap();
        let _ = std::fs::remove_file(&p_gray);
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(bytes[25], 0, "1bpp gray bitmap should write Grayscale PNG (color type 0)");
    }
}
