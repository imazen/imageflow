//! Zero-decode image probing and job resource estimates shared by imageflow hosts.
//!
//! One source of truth for "what is this blob and how much memory will a job on it need",
//! delegating to `zencodec` / `zencodecs` instead of host-side magic-byte tables:
//!
//! - [`detect_format`] / [`detect_mime_type`]: signature detection through
//!   `zencodec::ImageFormatRegistry::common()` (JPEG, PNG, GIF, WebP, AVIF, JXL codestream and
//!   container, HEIC, BMP, TIFF, ICO, QOI, PNM, Farbfeld, EXR, HDR, JP2, TGA, SVG, PDF, DNG/RAW).
//!   Needs only the first bytes of the file and never decodes pixels.
//! - [`probe_image`]: the signature plus a header probe through `zencodecs::from_bytes`
//!   (dimensions, alpha, animation, frame count, bit depth, HDR transfer). Formats whose decoder
//!   is not compiled in still report their format and MIME type, with `header == None`.
//! - [`estimate_still_job`]: decode + encode peak memory and working set from
//!   `zencodecs::estimate::{estimate_decode, estimate_encode, peak_job_bytes}` for a probed source,
//!   an optional output size and an optional encode target.

use zc::estimate::{ComputeEnvironment, ImageCharacteristics, ResourceEstimate};
use zencodecs::engine::{Coding, QualityLevel};
use zenpixels::PixelFormat;

pub use zencodecs::engine::Effort;
pub use zencodecs::ImageFormat;

/// Signature-only format detection (zero decode, header bytes only).
///
/// Returns `None` for bytes that match no known image signature.
#[must_use]
pub fn detect_format(data: &[u8]) -> Option<ImageFormat> {
    zc::ImageFormatRegistry::common().detect(data)
}

/// Primary MIME type for the detected image signature (e.g. `"image/avif"`, `"image/jxl"`).
///
/// Returns `None` for bytes that match no known image signature; hosts usually map that to
/// `application/octet-stream`.
#[must_use]
pub fn detect_mime_type(data: &[u8]) -> Option<&'static str> {
    detect_format(data).map(ImageFormat::mime_type)
}

/// Header facts read without decoding pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImageHeader {
    /// Stored canvas width in pixels.
    pub width: u32,
    /// Stored canvas height in pixels.
    pub height: u32,
    /// Whether the codec reports an alpha channel.
    pub has_alpha: bool,
    /// Whether the container holds a timed animation (APNG, animated WebP/GIF/AVIF/JXL).
    pub is_animation: bool,
    /// Displayed frame count when the header states it.
    pub frame_count: Option<u32>,
    /// Bits per channel when the header states it.
    pub bit_depth: Option<u8>,
    /// Whether the source signals a PQ or HLG transfer function.
    pub is_hdr: bool,
}

/// Result of [`probe_image`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ImageProbe {
    /// Detected container/codec format.
    pub format: ImageFormat,
    /// Primary MIME type for `format`.
    pub mime_type: &'static str,
    /// Header facts, or `None` when the format's decoder is not compiled in or the header
    /// could not be parsed from the supplied bytes.
    pub header: Option<ImageHeader>,
}

impl ImageProbe {
    /// Build a probe from a `zencodecs` header probe result.
    #[must_use]
    pub fn from_image_info(info: &zencodecs::ImageInfo) -> Self {
        let header = (info.width > 0 && info.height > 0).then(|| ImageHeader {
            width: info.width,
            height: info.height,
            has_alpha: info.has_alpha,
            is_animation: info.sequence.is_animation(),
            frame_count: info.frame_count(),
            bit_depth: info.source_color.bit_depth,
            is_hdr: zencodecs::ImageFacts::from_image_info(info).is_hdr,
        });
        Self { format: info.format, mime_type: info.format.mime_type(), header }
    }

    /// Stored `(width, height)` when the header was parsed.
    #[must_use]
    pub fn dimensions(&self) -> Option<(u32, u32)> {
        self.header.as_ref().map(|h| (h.width, h.height))
    }

    /// Whether the header reports a timed animation (`false` when unknown).
    #[must_use]
    pub fn is_animation(&self) -> bool {
        self.header.as_ref().is_some_and(|h| h.is_animation)
    }
}

/// Detect the format and read header facts without decoding pixels.
///
/// Returns `None` only when the bytes match no known image signature.
#[must_use]
pub fn probe_image(data: &[u8]) -> Option<ImageProbe> {
    let format = detect_format(data)?;
    let header = zencodecs::from_bytes_format(data, format)
        .ok()
        .and_then(|info| ImageProbe::from_image_info(&info).header);
    Some(ImageProbe { format, mime_type: format.mime_type(), header })
}

/// Encode target for [`estimate_still_job`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EncodeEstimateTarget {
    /// Output format the encode will produce.
    pub format: ImageFormat,
    /// Portable compute effort tier (mapped onto the codec's generic effort scale).
    pub effort: Effort,
    /// Calibrated 0-100 quality, or `None` for the default delivery profile.
    pub quality: Option<f32>,
    /// Whether the encode is lossless.
    pub lossless: bool,
}

impl EncodeEstimateTarget {
    /// Target `format` at `effort` with the default delivery quality.
    #[must_use]
    pub fn new(format: ImageFormat, effort: Effort) -> Self {
        Self { format, effort, quality: None, lossless: false }
    }

    /// Derive quality and lossless flags from a canonical [`Coding`] request.
    #[must_use]
    pub fn with_coding(mut self, coding: &Coding) -> Self {
        match coding {
            Coding::CalibratedQuality(q) => self.quality = Some(*q),
            Coding::QualityProfile { level, dpr } => {
                self.quality = Some(level.calibrated_quality(*dpr));
            }
            Coding::Lossless => self.lossless = true,
            _ => {}
        }
        self
    }

    fn quality_intent(&self) -> zencodecs::QualityIntent {
        let q = self.quality.unwrap_or_else(|| QualityLevel::Good.calibrated_quality(1.0));
        let speed = match self.effort {
            Effort::Fast => zencodecs::EncodeSpeed::Fastest,
            Effort::Thorough => zencodecs::EncodeSpeed::Offline,
            _ => zencodecs::EncodeSpeed::Realtime,
        };
        zencodecs::QualityIntent::from_quality(q)
            .with_effort(speed.generic_effort(self.format))
            .with_lossless(self.lossless)
    }
}

/// Resource estimate for one still decode -> (resize) -> encode job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct StillJobEstimate {
    /// Source pixel count.
    pub input_pixels: u64,
    /// Output pixel count.
    pub output_pixels: u64,
    /// Bytes of live pixel frames (at least 4 B/px): the decoded source frame, plus the output
    /// frame when the job resizes (both are resident during the resample).
    pub working_set_bytes: u64,
    /// Conservative peak job memory: `max(decode peak, encode peak)` plus live frames, as
    /// reported by `zencodecs::estimate::peak_job_bytes` (codec working sets are 0 for codecs
    /// that do not model them, so the frames dominate).
    pub peak_memory_bytes: u64,
}

/// Decoded working pixel format implied by a probe (8- or 16-bit, with or without alpha).
#[must_use]
pub fn working_pixel_format(probe: &ImageProbe) -> PixelFormat {
    let (alpha, deep) = probe
        .header
        .as_ref()
        .map(|h| (h.has_alpha, h.bit_depth.is_some_and(|d| d > 8) || h.is_hdr))
        .unwrap_or((true, false));
    match (alpha, deep) {
        (false, false) => PixelFormat::RGB8_SRGB,
        (true, false) => PixelFormat::RGBA8_SRGB,
        (false, true) => PixelFormat::RGB16_SRGB,
        (true, true) => PixelFormat::RGBA16_SRGB,
    }
}

/// Estimate peak memory and working set for decoding `probe`, optionally resizing to
/// `output_dims`, and optionally encoding to `target`.
///
/// Returns `None` when the probe has no header dimensions.
#[must_use]
pub fn estimate_still_job(
    probe: &ImageProbe,
    output_dims: Option<(u32, u32)>,
    target: Option<&EncodeEstimateTarget>,
) -> Option<StillJobEstimate> {
    let (w, h) = probe.dimensions()?;
    let fmt = working_pixel_format(probe);
    // Pipeline frames are at least 4 B/px (RGBA8/BGRA8 intermediates, matching
    // `zencodecs::estimate`'s frame-buffer convention); deep sources need more.
    let bpp = u64::try_from(fmt.layout().bytes_per_pixel()).unwrap_or(4).max(4);
    let (ow, oh) = output_dims.filter(|&(a, b)| a > 0 && b > 0).unwrap_or((w, h));
    let input_pixels = u64::from(w).saturating_mul(u64::from(h));
    let output_pixels = u64::from(ow).saturating_mul(u64::from(oh));
    let input_frame = input_pixels.saturating_mul(bpp);
    let output_frame = output_pixels.saturating_mul(bpp);
    let resized = (ow, oh) != (w, h);
    let working_set_bytes =
        if resized { input_frame.saturating_add(output_frame) } else { input_frame };

    let compute = ComputeEnvironment::conservative();
    let src_chars = ImageCharacteristics::new(w, h, fmt.clone());
    let dec = zencodecs::estimate::estimate_decode(probe.format, &src_chars, &compute);
    let dec_peak = dec.peak_memory_bytes_est().unwrap_or(input_frame).max(input_frame);

    let mut peak = dec_peak.max(working_set_bytes);
    if let Some(t) = target {
        let out_chars = ImageCharacteristics::new(ow, oh, fmt);
        let qi = t.quality_intent();
        let enc = zencodecs::estimate::estimate_encode(t.format, &qi, None, &out_chars, &compute)
            .unwrap_or_else(|_| ResourceEstimate::unknown());
        let (_avg, max) = zencodecs::estimate::peak_job_bytes(&dec, &enc, &out_chars);
        // While encoding a resized frame the decoded source may already be released, but the
        // job never holds less than the encode peak plus its own output frame.
        peak = peak.max(max).max(output_frame);
    }

    Some(StillJobEstimate {
        input_pixels,
        output_pixels,
        working_set_bytes,
        peak_memory_bytes: peak,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real (CRC-valid) PNG encoded with the `png` crate; color type 2 = RGB, 6 = RGBA.
    fn png_header(w: u32, h: u32, color_type: u8) -> Vec<u8> {
        let (color, channels) = match color_type {
            6 => (png::ColorType::Rgba, 4usize),
            _ => (png::ColorType::Rgb, 3usize),
        };
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(color);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().expect("png header");
            writer
                .write_image_data(&vec![0u8; w as usize * h as usize * channels])
                .expect("png data");
        }
        out
    }

    fn ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let size = 16 + 4 * compat.len() as u32;
        let mut v = size.to_be_bytes().to_vec();
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(major);
        v.extend_from_slice(&0u32.to_be_bytes());
        for c in compat {
            v.extend_from_slice(*c);
        }
        v.resize(v.len() + 16, 0);
        v
    }

    #[test]
    fn mime_detection_covers_modern_and_legacy_signatures() {
        let cases: &[(&[u8], &str)] = &[
            (&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F', 0, 1], "image/jpeg"),
            (b"GIF89a\x01\x00\x01\x00\x00\x00\x00", "image/gif"),
            (b"RIFF\x24\x00\x00\x00WEBPVP8 ", "image/webp"),
            (&[0xFF, 0x0A, 0xFA, 0x7F, 0, 0, 0, 0, 0, 0, 0, 0], "image/jxl"),
            (
                &[0, 0, 0, 0x0C, b'J', b'X', b'L', b' ', 0x0D, 0x0A, 0x87, 0x0A, 0, 0, 0, 0],
                "image/jxl",
            ),
            (b"II*\x00\x08\x00\x00\x00\x00\x00\x00\x00", "image/tiff"),
            (b"MM\x00*\x00\x00\x00\x08\x00\x00\x00\x00", "image/tiff"),
        ];
        for (bytes, mime) in cases {
            assert_eq!(detect_mime_type(bytes), Some(*mime), "{bytes:02x?}");
        }
        assert_eq!(detect_mime_type(&png_header(4, 4, 6)), Some("image/png"));
        assert_eq!(detect_mime_type(&ftyp(b"avif", &[b"mif1"])), Some("image/avif"));
        assert_eq!(detect_mime_type(&ftyp(b"mif1", &[b"avif", b"miaf"])), Some("image/avif"));
        assert_eq!(detect_format(&ftyp(b"heic", &[b"mif1"])), Some(ImageFormat::Heic));
        // An MP4 `ftyp` is not an image: never report it as AVIF.
        assert_eq!(detect_mime_type(&ftyp(b"isom", &[b"mp41"])), None);
        assert_eq!(detect_mime_type(b"not an image at all"), None);
        assert_eq!(detect_mime_type(&[]), None);
    }

    #[test]
    fn probe_reads_png_header_without_decoding() {
        let p = probe_image(&png_header(640, 480, 6)).expect("png");
        assert_eq!(p.format, ImageFormat::Png);
        assert_eq!(p.mime_type, "image/png");
        let h = p.header.as_ref().expect("png header parsed");
        assert_eq!((h.width, h.height), (640, 480));
        assert!(h.has_alpha);
        assert!(!h.is_animation);
        assert_eq!(working_pixel_format(&p), PixelFormat::RGBA8_SRGB);

        let rgb = probe_image(&png_header(640, 480, 2)).unwrap();
        assert_eq!(working_pixel_format(&rgb), PixelFormat::RGB8_SRGB);
    }

    #[test]
    fn estimate_accounts_for_resize_and_alpha() {
        let p = probe_image(&png_header(1000, 800, 2)).unwrap();
        let same = estimate_still_job(&p, None, None).unwrap();
        assert_eq!(same.input_pixels, 800_000);
        assert_eq!(same.output_pixels, 800_000);
        assert_eq!(same.working_set_bytes, 800_000 * 4);
        assert!(same.peak_memory_bytes >= same.working_set_bytes);

        let target = EncodeEstimateTarget::new(ImageFormat::WebP, Effort::Fast);
        let small = estimate_still_job(&p, Some((100, 80)), Some(&target)).unwrap();
        assert_eq!(small.output_pixels, 8_000);
        assert_eq!(small.working_set_bytes, (800_000 + 8_000) * 4);
        assert!(small.peak_memory_bytes >= small.working_set_bytes);

        let alpha = probe_image(&png_header(1000, 800, 6)).unwrap();
        let a = estimate_still_job(&alpha, None, None).unwrap();
        assert_eq!(a.working_set_bytes, 800_000 * 4);
    }

    #[test]
    fn signature_without_parsable_header_still_reports_format() {
        let p = probe_image(&ftyp(b"avif", &[b"mif1"])).expect("avif signature");
        assert_eq!(p.mime_type, "image/avif");
        assert!(p.header.is_none());
        assert!(estimate_still_job(&p, None, None).is_none());
    }
}
