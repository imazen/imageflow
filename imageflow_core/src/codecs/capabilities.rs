//! Internal two-tier magic-byte sniffing, monotonic `CodecRestrictions`
//! evaluation, and `v1/capabilities` / `v1/context/capabilities` builders.

use super::EnabledCodecs;
use crate::{Context, ErrorCategory, ErrorKind, FlowError, Result};
use imageflow_types::json_messages::{
    AbiVersion, CapabilitiesV1Response, CodecCapability, ContextCapabilitiesV1Response,
    ErrorDetails, FormatCapability,
};
use imageflow_types::{AllowDenyList, CodecRestrictions, EncoderPreset, OutputImageFormat};
use std::collections::{BTreeMap, BTreeSet};

/// Native C ABI version advertised by `v1/capabilities`.
/// Kept in lockstep with `imageflow_abi::abi_version`.
pub const ABI_VER_MAJOR: u32 = 3;
pub const ABI_VER_MINOR: u32 = 3;

/// Fast-path magic-byte sniff prefix size (bytes).
///
/// 64 bytes identifies every classic web format (`jpeg`, `png`, `gif`, `webp`,
/// `bmp`), `jxl`, plain `tiff` (in fast mode), and virtually every real `.avif`
/// file (`ftyp` box with up to 12 compatible brands) in a single tiny read.
pub const FAST_SNIFF_BYTES: usize = 64;

/// Maximum bytes read to inspect an oversized ISOBMFF `ftyp` box when
/// `major_brand` is `mif1`/`msf1` and compatible brands extend past 64 bytes.
pub const MAX_FTYP_SNIFF_BYTES: usize = 512;

/// Maximum bytes read when TIFF/DNG/RAW IFD0 variant disambiguation is requested.
pub const DEEP_TIFF_SNIFF_BYTES: usize = zc::ImageFormat::RECOMMENDED_PROBE_BYTES;

/// Maximum bytes scanned for XML/SVG headers when SVG detection is enabled.
pub const DEEP_SVG_SNIFF_BYTES: usize = 1024;

const HEIC_BRANDS: &[&[u8; 4]] =
    &[b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm", b"hevs"];
const AVIF_BRANDS: &[&[u8; 4]] = &[b"avif", b"avis"];

const WEB_CLASSIC_FORMATS: &[&str] = &["gif", "jpeg", "png", "webp"];
const WEB_MODERN_FORMATS: &[&str] = &["avif", "gif", "jpeg", "jxl", "png", "webp"];

/// All canonical codec implementation names recognized across both `zen-codecs`
/// and `c-codecs` builds so security configs remain feature-flag portable.
const KNOWN_CODECS: &[&str] = &[
    "zenjpeg",
    "zenpng",
    "zenwebp",
    "zengif",
    "zenavif",
    "zenjxl",
    "zenbitmaps",
    "mozjpeg-rs",
    "lodepng",
    "mozjpeg",
    "libpng",
    "libwebp",
    "pngquant",
];

/// Result of tiered magic-byte sniffing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SniffOutcome {
    /// Format unambiguously identified from the provided prefix.
    Detected(zc::ImageFormat),
    /// Prefix begins a multi-variant container whose decisive bytes lie beyond
    /// the supplied prefix length; re-call with up to `recommended_bytes`.
    NeedsMoreBytes { provisional: &'static str, recommended_bytes: usize },
    /// Prefix does not match any recognized image format.
    Unknown,
}

/// Canonical lowercase format name for a [`zc::ImageFormat`].
pub fn format_name(fmt: zc::ImageFormat) -> &'static str {
    fmt.definition().map_or("unknown", |d| d.name)
}

fn is_tiff_header(data: &[u8]) -> bool {
    data.len() >= 4
        && ((data[0] == b'I' && data[1] == b'I' && data[2] == 42 && data[3] == 0)
            || (data[0] == b'M' && data[1] == b'M' && data[2] == 0 && data[3] == 42))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ifd0Scan {
    has_dng: bool,
    has_subifd: bool,
    truncated: bool,
}

/// Overflow-checked scan of TIFF IFD0 for DNGVersion (`0xC612`) and SubIFDs (`0x014A`),
/// also reporting whether IFD0 extended past `data.len()`.
fn scan_tiff_ifd0(data: &[u8]) -> Ifd0Scan {
    if data.len() < 8 {
        return Ifd0Scan { has_dng: false, has_subifd: false, truncated: true };
    }
    let big_endian = data[0] == b'M';
    let ifd_offset = if big_endian {
        u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize
    } else {
        u32::from_le_bytes([data[4], data[5], data[6], data[7]]) as usize
    };
    let Some(count_end) = ifd_offset.checked_add(2) else {
        return Ifd0Scan { has_dng: false, has_subifd: false, truncated: false };
    };
    let Some(count_bytes) = data.get(ifd_offset..count_end) else {
        // IFD0 starts past our prefix; only worth reading deeper if it could fit in 4 KB.
        let truncated = ifd_offset < DEEP_TIFF_SNIFF_BYTES;
        return Ifd0Scan { has_dng: false, has_subifd: false, truncated };
    };
    let entry_count = if big_endian {
        u16::from_be_bytes([count_bytes[0], count_bytes[1]]) as usize
    } else {
        u16::from_le_bytes([count_bytes[0], count_bytes[1]]) as usize
    };
    let mut has_dng = false;
    let mut has_subifd = false;
    let mut truncated = false;
    for i in 0..entry_count {
        let Some(off) = i.checked_mul(12).and_then(|delta| count_end.checked_add(delta)) else {
            break;
        };
        let Some(end) = off.checked_add(2) else {
            break;
        };
        let Some(tag_bytes) = data.get(off..end) else {
            truncated = true;
            break;
        };
        let tag = if big_endian {
            u16::from_be_bytes([tag_bytes[0], tag_bytes[1]])
        } else {
            u16::from_le_bytes([tag_bytes[0], tag_bytes[1]])
        };
        if tag == 0xC612 {
            has_dng = true;
            break;
        }
        if tag == 0x014A {
            has_subifd = true;
        }
        if tag > 0xC612 {
            break;
        }
    }
    Ifd0Scan { has_dng, has_subifd, truncated }
}

fn sniff_isobmff(bytes: &[u8]) -> Option<SniffOutcome> {
    if bytes.len() < 8 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    if bytes.len() < 12 {
        return Some(SniffOutcome::NeedsMoreBytes {
            provisional: "isobmff",
            recommended_bytes: FAST_SNIFF_BYTES,
        });
    }
    let size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let (major_start, declared_end): (usize, Option<u64>) = match size {
        0 => (8, None),
        1 => {
            if bytes.len() < 16 {
                return Some(SniffOutcome::NeedsMoreBytes {
                    provisional: "isobmff",
                    recommended_bytes: FAST_SNIFF_BYTES,
                });
            }
            let ext = u64::from_be_bytes(bytes[8..16].try_into().ok()?);
            (16, Some(ext))
        }
        s => (8, Some(u64::from(s))),
    };
    let compatible_start = major_start + 8;
    if let Some(end) = declared_end
        && (end < compatible_start as u64 || end % 4 != 0)
    {
        return Some(SniffOutcome::Unknown);
    }
    let Some(major) = bytes.get(major_start..major_start + 4) else {
        return Some(SniffOutcome::NeedsMoreBytes {
            provisional: "isobmff",
            recommended_bytes: FAST_SNIFF_BYTES,
        });
    };

    if AVIF_BRANDS.iter().any(|b| major == *b) {
        return Some(SniffOutcome::Detected(zc::ImageFormat::Avif));
    }
    if HEIC_BRANDS.iter().any(|b| major == *b) {
        return Some(SniffOutcome::Detected(zc::ImageFormat::Heic));
    }
    if major == b"crx " {
        return Some(SniffOutcome::Detected(zc::ImageFormat::Raw));
    }

    if matches!(major, b"mif1" | b"msf1") {
        let target_end = declared_end
            .map_or(MAX_FTYP_SNIFF_BYTES, |e| (e.min(MAX_FTYP_SNIFF_BYTES as u64)) as usize);
        let visible_end = target_end.min(bytes.len());
        let compatible = bytes.get(compatible_start..visible_end).unwrap_or(&[]);
        // Check AVIF brands first (AVIF wins over HEIC in ambiguous mif1/msf1 containers).
        if compatible.as_chunks::<4>().0.iter().any(|code| AVIF_BRANDS.contains(&code)) {
            return Some(SniffOutcome::Detected(zc::ImageFormat::Avif));
        }
        // Only ask for more bytes if the declared ftyp box actually extends beyond our prefix.
        if bytes.len() < target_end {
            return Some(SniffOutcome::NeedsMoreBytes {
                provisional: "isobmff",
                recommended_bytes: target_end,
            });
        }
        if compatible.as_chunks::<4>().0.iter().any(|code| HEIC_BRANDS.contains(&code)) {
            return Some(SniffOutcome::Detected(zc::ImageFormat::Heic));
        }
    }

    Some(SniffOutcome::Unknown)
}

fn could_be_truncated_svg(data: &[u8]) -> bool {
    if data.is_empty() || data.len() >= DEEP_SVG_SNIFF_BYTES {
        return false;
    }
    let start = if data.starts_with(&[0xEF, 0xBB, 0xBF]) { 3 } else { 0 };
    let mut i = start;
    while i < data.len() && data[i].is_ascii_whitespace() {
        i += 1;
    }
    let trimmed = &data[i..];
    if trimmed.is_empty() {
        return true;
    }
    trimmed[0] == b'<'
        && (trimmed.len() < 5
            || trimmed.get(..5).is_some_and(|p| p.eq_ignore_ascii_case(b"<?xml"))
            || trimmed.get(..9).is_some_and(|p| p.eq_ignore_ascii_case(b"<!doctype")))
}

/// Two-tier magic-byte format detection.
///
/// - Fast path (`disambiguate_variants == false`, `allow_svg == false`,
///   `allow_tga == false`): identifies JPEG, PNG, GIF, WebP, JXL, BMP, standard
///   `.avif`/`.heic`, plain TIFF, ICO, QOI, PDF, EXR, HDR, JP2, Farbfeld, and
///   PNM from at most 64 bytes, only returning `NeedsMoreBytes` for a genuinely
///   truncated ISOBMFF `ftyp` box (`major_brand` `mif1`/`msf1` with declared
///   box size > `bytes.len()`).
/// - Deep path (`disambiguate_variants == true`): additionally distinguishes
///   TIFF vs DNG (`0xC612`) vs Camera RAW (`0x014A`/CR2), requesting up to
///   4096 B ONLY when a TIFF header's IFD0 is truncated past `bytes.len()`.
pub fn sniff_format_tiered(
    bytes: &[u8],
    disambiguate_variants: bool,
    allow_svg: bool,
    allow_tga: bool,
) -> SniffOutcome {
    if bytes.is_empty() {
        return SniffOutcome::Unknown;
    }

    // 1. Hot web formats with tiny fixed magic prefixes (2–12 bytes).
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return SniffOutcome::Detected(zc::ImageFormat::Jpeg);
    }
    if bytes.len() >= 8 && bytes[..8] == [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A] {
        return SniffOutcome::Detected(zc::ImageFormat::Png);
    }
    if bytes.len() >= 6
        && bytes[..3] == *b"GIF"
        && bytes[3] == b'8'
        && (bytes[4] == b'7' || bytes[4] == b'9')
        && bytes[5] == b'a'
    {
        return SniffOutcome::Detected(zc::ImageFormat::Gif);
    }
    if bytes.len() >= 12 && bytes[..4] == *b"RIFF" && bytes[8..12] == *b"WEBP" {
        return SniffOutcome::Detected(zc::ImageFormat::WebP);
    }

    // 2. ISOBMFF containers (AVIF / HEIC / Canon CR3).
    if let Some(outcome) = sniff_isobmff(bytes) {
        return outcome;
    }

    // 3. JXL & BMP (2–12 bytes).
    if (bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0x0A)
        || (bytes.len() >= 12
            && bytes[..4] == [0x00, 0x00, 0x00, 0x0C]
            && bytes[4..8] == *b"JXL "
            && bytes[8..12] == [0x0D, 0x0A, 0x87, 0x0A])
    {
        return SniffOutcome::Detected(zc::ImageFormat::Jxl);
    }
    if bytes.len() >= 2 && bytes[0] == b'B' && bytes[1] == b'M' {
        return SniffOutcome::Detected(zc::ImageFormat::Bmp);
    }

    // 4. Non-TIFF Camera RAW fixed magics (Olympus ORF, Fuji RAF, Panasonic RW2).
    if (bytes.len() >= 4
        && bytes[0] == b'I'
        && bytes[1] == b'I'
        && bytes[2] == 0x52
        && bytes[3] == 0x4F)
        || (bytes.len() >= 8 && &bytes[..8] == b"FUJIFILM")
        || (bytes.len() >= 4
            && bytes[0] == b'I'
            && bytes[1] == b'I'
            && bytes[2] == 0x55
            && bytes[3] == 0x00)
    {
        return SniffOutcome::Detected(zc::ImageFormat::Raw);
    }

    // 5. TIFF / DNG / TIFF-based RAW family.
    if is_tiff_header(bytes) {
        if !disambiguate_variants {
            return SniffOutcome::Detected(zc::ImageFormat::Tiff);
        }
        if bytes.len() >= 16 && &bytes[8..16] == b"APPLEDNG" {
            return SniffOutcome::Detected(zc::ImageFormat::Dng);
        }
        if bytes.len() >= 10 && bytes[8] == b'C' && bytes[9] == b'R' {
            return SniffOutcome::Detected(zc::ImageFormat::Raw);
        }
        let scan = scan_tiff_ifd0(bytes);
        if scan.has_dng {
            return SniffOutcome::Detected(zc::ImageFormat::Dng);
        }
        if scan.truncated && bytes.len() < DEEP_TIFF_SNIFF_BYTES {
            return SniffOutcome::NeedsMoreBytes {
                provisional: "tiff",
                recommended_bytes: DEEP_TIFF_SNIFF_BYTES,
            };
        }
        if scan.has_subifd {
            return SniffOutcome::Detected(zc::ImageFormat::Raw);
        }
        return SniffOutcome::Detected(zc::ImageFormat::Tiff);
    }

    // 6. Remaining fixed-magic built-in formats (delegated to zencodec definitions).
    const OTHER_FIXED: &[zc::ImageFormat] = &[
        zc::ImageFormat::Farbfeld,
        zc::ImageFormat::Pnm,
        zc::ImageFormat::Ico,
        zc::ImageFormat::Qoi,
        zc::ImageFormat::Pdf,
        zc::ImageFormat::Exr,
        zc::ImageFormat::Hdr,
        zc::ImageFormat::Jp2,
    ];
    for &fmt in OTHER_FIXED {
        if let Some(def) = fmt.definition()
            && (def.detect)(bytes)
        {
            return SniffOutcome::Detected(fmt);
        }
    }

    // 7. Opt-in heuristic/text formats (TGA & SVG).
    if allow_tga
        && let Some(def) = zc::ImageFormat::Tga.definition()
        && (def.detect)(bytes)
    {
        return SniffOutcome::Detected(zc::ImageFormat::Tga);
    }
    if allow_svg {
        if let Some(def) = zc::ImageFormat::Svg.definition()
            && (def.detect)(bytes)
        {
            return SniffOutcome::Detected(zc::ImageFormat::Svg);
        }
        if could_be_truncated_svg(bytes) {
            return SniffOutcome::NeedsMoreBytes {
                provisional: "svg",
                recommended_bytes: DEEP_SVG_SNIFF_BYTES,
            };
        }
    }

    SniffOutcome::Unknown
}

// ---------------------------------------------------------------------------
// CodecRestrictions validation, monotonic intersection, and EnabledCodecs filter
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, PartialEq, Eq)]
enum ListDomain {
    Format,
    Codec,
}

fn all_canonical_formats() -> BTreeSet<String> {
    zc::ImageFormatRegistry::common().formats().iter().map(|d| d.name.to_owned()).collect()
}

/// Map canonical format names AND every extension registered in `zencodec`
/// (e.g. `"jpg"` / `"jpe"` / `"jfif"` -> `"jpeg"`, `"tif"` -> `"tiff"`,
/// `"heif"` -> `"heic"`) to the canonical lowercase format name.
fn format_alias_map() -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let registry = zc::ImageFormatRegistry::common();
    let formats = registry.formats();
    // Insert canonical names first so an extension from another format can
    // never shadow a canonical name.
    for def in formats {
        let canonical = def.name.to_ascii_lowercase();
        map.insert(canonical.clone(), canonical);
    }
    for def in formats {
        let canonical = def.name.to_ascii_lowercase();
        for &ext in def.extensions {
            let alias = ext.trim().to_ascii_lowercase();
            if !alias.is_empty() {
                map.entry(alias).or_insert_with(|| canonical.clone());
            }
        }
    }
    map
}

fn all_canonical_codecs() -> BTreeSet<String> {
    KNOWN_CODECS.iter().map(|&s| s.to_owned()).collect()
}

/// Collect plain (non-`@preset`, non-empty) tokens from all `deny` lists in
/// `restrictions` that match neither a known format/extension alias nor a
/// known codec implementation name. Returned sorted and deduplicated so
/// `v1/context/restrict_security` can surface typos alongside forward-compat
/// unknown names.
pub(crate) fn collect_unrecognized_deny_tokens(r: &CodecRestrictions) -> Vec<String> {
    let format_aliases = format_alias_map();
    let known_codecs = all_canonical_codecs();
    let mut unknown = BTreeSet::new();

    for list in [r.decode_formats.as_ref(), r.encode_formats.as_ref()].into_iter().flatten() {
        for raw in &list.deny {
            let norm = raw.trim().to_ascii_lowercase();
            if !norm.is_empty() && !norm.starts_with('@') && !format_aliases.contains_key(&norm) {
                unknown.insert(norm);
            }
        }
    }
    for list in [r.decoders.as_ref(), r.encoders.as_ref()].into_iter().flatten() {
        for raw in &list.deny {
            let norm = raw.trim().to_ascii_lowercase();
            if !norm.is_empty() && !norm.starts_with('@') && !known_codecs.contains(&norm) {
                unknown.insert(norm);
            }
        }
    }
    unknown.into_iter().collect()
}

struct RestrictionVocab {
    known_formats: BTreeSet<String>,
    format_aliases: BTreeMap<String, String>,
    known_codecs: BTreeSet<String>,
}

impl RestrictionVocab {
    fn new() -> Self {
        Self {
            known_formats: all_canonical_formats(),
            format_aliases: format_alias_map(),
            known_codecs: all_canonical_codecs(),
        }
    }
}

fn expand_token(
    token: &str,
    domain: ListDomain,
    field_name: &str,
    allow_unknown: bool,
    vocab: &RestrictionVocab,
    out: &mut BTreeSet<String>,
) -> Result<()> {
    let normalized = token.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(nerror!(
            ErrorKind::InvalidArgument,
            "codec_restrictions.{} contains an empty entry",
            field_name
        ));
    }
    if normalized.starts_with('@') {
        match (domain, normalized.as_str()) {
            (ListDomain::Format, "@web_classic") => {
                out.extend(WEB_CLASSIC_FORMATS.iter().map(|&s| s.to_owned()));
                Ok(())
            }
            (ListDomain::Format, "@web_modern") => {
                out.extend(WEB_MODERN_FORMATS.iter().map(|&s| s.to_owned()));
                Ok(())
            }
            (ListDomain::Format, "@all") => {
                out.extend(vocab.known_formats.iter().cloned());
                Ok(())
            }
            (ListDomain::Codec, "@all") => {
                out.extend(vocab.known_codecs.iter().cloned());
                Ok(())
            }
            _ => Err(nerror!(
                ErrorKind::InvalidArgument,
                "Unknown or domain-mismatched preset '{}' in codec_restrictions.{}",
                token,
                field_name
            )),
        }
    } else {
        let resolved = match domain {
            ListDomain::Format => vocab.format_aliases.get(&normalized).cloned(),
            ListDomain::Codec => {
                vocab.known_codecs.contains(&normalized).then(|| normalized.clone())
            }
        };
        match resolved {
            Some(canonical) => {
                out.insert(canonical);
                Ok(())
            }
            None if allow_unknown => {
                out.insert(normalized);
                Ok(())
            }
            None => Err(nerror!(
                ErrorKind::InvalidArgument,
                "Unrecognized entry '{}' in codec_restrictions.{}",
                token,
                field_name
            )),
        }
    }
}

struct ExpandedAllowDeny {
    allow: Option<BTreeSet<String>>,
    deny: BTreeSet<String>,
}

fn expand_allow_deny(
    list: &AllowDenyList,
    domain: ListDomain,
    field_name: &str,
    vocab: &RestrictionVocab,
) -> Result<ExpandedAllowDeny> {
    let mut deny = BTreeSet::new();
    for item in &list.deny {
        // Unknown plain names in `deny` are accepted for forward compatibility
        // (e.g. denying a future format against an older binary); empty entries
        // and unknown/mismatched `@preset` tokens still fail with 400.
        expand_token(item, domain, field_name, true, vocab, &mut deny)?;
    }
    let allow = match &list.allow {
        None => None,
        Some(items) => {
            let mut set = BTreeSet::new();
            for item in items {
                expand_token(item, domain, field_name, false, vocab, &mut set)?;
            }
            Some(set)
        }
    };
    Ok(ExpandedAllowDeny { allow, deny })
}

impl ExpandedAllowDeny {
    fn permits(&self, name: &str) -> bool {
        if self.deny.contains(name) {
            return false;
        }
        match &self.allow {
            Some(allowed) => allowed.contains(name),
            None => true,
        }
    }

    fn into_allow_deny_list(self) -> AllowDenyList {
        // Always subtract `deny` from `allow` so one-sided and two-sided merges
        // normalize identically and repeated setter calls are idempotent.
        let mut out = AllowDenyList::default();
        out.allow = self.allow.map(|s| s.difference(&self.deny).cloned().collect());
        out.deny = self.deny.into_iter().collect();
        out
    }
}

fn intersect_allow_deny_opt(
    upper: Option<&AllowDenyList>,
    lower: Option<&AllowDenyList>,
    domain: ListDomain,
    field_name: &str,
    vocab: &RestrictionVocab,
) -> Result<Option<AllowDenyList>> {
    match (upper, lower) {
        (None, None) => Ok(None),
        (Some(u), None) => {
            let eu = expand_allow_deny(u, domain, field_name, vocab)?;
            Ok(Some(eu.into_allow_deny_list()))
        }
        (None, Some(l)) => {
            let el = expand_allow_deny(l, domain, field_name, vocab)?;
            Ok(Some(el.into_allow_deny_list()))
        }
        (Some(u), Some(l)) => {
            let eu = expand_allow_deny(u, domain, field_name, vocab)?;
            let el = expand_allow_deny(l, domain, field_name, vocab)?;
            let deny: BTreeSet<String> = eu.deny.union(&el.deny).cloned().collect();
            let allow = match (eu.allow, el.allow) {
                (None, None) => None,
                (Some(a), None) | (None, Some(a)) => Some(a.difference(&deny).cloned().collect()),
                (Some(a), Some(b)) => {
                    Some(a.intersection(&b).filter(|x| !deny.contains(*x)).cloned().collect())
                }
            };
            Ok(Some(ExpandedAllowDeny { allow, deny }.into_allow_deny_list()))
        }
    }
}

/// Validate and monotonically intersect two optional [`CodecRestrictions`].
///
/// - Rejects unknown `@presets`, mismatched preset domains, empty tokens, and
///   unrecognized format/codec names (fail-closed).
/// - Normalizes format extension aliases (e.g. `"jpg"` -> `"jpeg"`,
///   `"tif"` -> `"tiff"`) to canonical format names before evaluating allow/deny.
/// - Intersects `allow` sets and unions `deny` sets so child layers can only
///   restrict further, never widen an upper security ceiling.
pub(crate) fn intersect_codec_restrictions(
    upper: Option<&CodecRestrictions>,
    lower: Option<&CodecRestrictions>,
) -> Result<Option<Box<CodecRestrictions>>> {
    if upper.is_none() && lower.is_none() {
        return Ok(None);
    }
    let vocab = RestrictionVocab::new();
    let mut merged = CodecRestrictions::new();
    merged.decode_formats = intersect_allow_deny_opt(
        upper.and_then(|u| u.decode_formats.as_ref()),
        lower.and_then(|l| l.decode_formats.as_ref()),
        ListDomain::Format,
        "decode_formats",
        &vocab,
    )?;
    merged.encode_formats = intersect_allow_deny_opt(
        upper.and_then(|u| u.encode_formats.as_ref()),
        lower.and_then(|l| l.encode_formats.as_ref()),
        ListDomain::Format,
        "encode_formats",
        &vocab,
    )?;
    merged.decoders = intersect_allow_deny_opt(
        upper.and_then(|u| u.decoders.as_ref()),
        lower.and_then(|l| l.decoders.as_ref()),
        ListDomain::Codec,
        "decoders",
        &vocab,
    )?;
    merged.encoders = intersect_allow_deny_opt(
        upper.and_then(|u| u.encoders.as_ref()),
        lower.and_then(|l| l.encoders.as_ref()),
        ListDomain::Codec,
        "encoders",
        &vocab,
    )?;
    Ok(Some(Box::new(merged)))
}

/// Filter `base` according to `restrictions`, preserving codec preference order.
pub(crate) fn filter_enabled_codecs(
    base: &EnabledCodecs,
    restrictions: &CodecRestrictions,
) -> Result<EnabledCodecs> {
    let vocab = RestrictionVocab::new();

    let dec_fmt = restrictions
        .decode_formats
        .as_ref()
        .map(|l| expand_allow_deny(l, ListDomain::Format, "decode_formats", &vocab))
        .transpose()?;
    let enc_fmt = restrictions
        .encode_formats
        .as_ref()
        .map(|l| expand_allow_deny(l, ListDomain::Format, "encode_formats", &vocab))
        .transpose()?;
    let dec_impl = restrictions
        .decoders
        .as_ref()
        .map(|l| expand_allow_deny(l, ListDomain::Codec, "decoders", &vocab))
        .transpose()?;
    let enc_impl = restrictions
        .encoders
        .as_ref()
        .map(|l| expand_allow_deny(l, ListDomain::Codec, "encoders", &vocab))
        .transpose()?;

    let mut out = EnabledCodecs { decoders: Default::default(), encoders: Default::default() };
    for &d in base.decoders.iter() {
        let fmt_ok = dec_fmt.as_ref().is_none_or(|f| f.permits(d.format_name()));
        let impl_ok = dec_impl.as_ref().is_none_or(|f| f.permits(d.implementation_name()));
        if fmt_ok && impl_ok {
            out.decoders.push(d);
        }
    }
    for &e in base.encoders.iter() {
        let fmt_ok = enc_fmt.as_ref().is_none_or(|f| f.permits(e.format_name()));
        let impl_ok = enc_impl.as_ref().is_none_or(|f| f.permits(e.implementation_name()));
        if fmt_ok && impl_ok {
            out.encoders.push(e);
        }
    }
    // Under `c-codecs`, C `pngquant` delegates PNG writing to `LodepngEncoder`,
    // so if `LodePngEncoder` is disabled, `PngQuantEncoder` cannot actually run;
    // drop it here so `v1/context/capabilities` never advertises an unusable encoder.
    #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
    {
        if !out.encoders.contains(&super::NamedEncoders::LodePngEncoder) {
            out.encoders.retain(|e| *e != super::NamedEncoders::PngQuantEncoder);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Denial classification & Capabilities Builders
// ---------------------------------------------------------------------------

/// Classify why no enabled decoder could handle `detected`:
/// - `"format_unsupported"` when no decoder for `detected` is compiled in
/// - `"format_denied"` when `decode_formats` (or context decoder disablement) denies the format
/// - `"codec_denied"` when `decode_formats` permits it, but `decoders` restrictions excluded all decoders
pub(crate) fn classify_decode_denial(
    detected: zc::ImageFormat,
    restrictions: Option<&CodecRestrictions>,
) -> &'static str {
    let library_has =
        EnabledCodecs::default().decoders.iter().any(|d| d.zencodec_format() == detected);
    if !library_has {
        return "format_unsupported";
    }
    let fmt_name = format_name(detected);
    if let Some(r) = restrictions {
        let vocab = RestrictionVocab::new();
        if let Some(ref fmt_list) = r.decode_formats
            && let Ok(expanded) =
                expand_allow_deny(fmt_list, ListDomain::Format, "decode_formats", &vocab)
            && !expanded.permits(fmt_name)
        {
            return "format_denied";
        }
        if r.decoders.is_some() {
            return "codec_denied";
        }
    }
    "format_denied"
}

fn output_format_to_zencodec(fmt: OutputImageFormat) -> Option<zc::ImageFormat> {
    match fmt {
        OutputImageFormat::Jpeg | OutputImageFormat::Jpg => Some(zc::ImageFormat::Jpeg),
        OutputImageFormat::Png => Some(zc::ImageFormat::Png),
        OutputImageFormat::Gif => Some(zc::ImageFormat::Gif),
        OutputImageFormat::Webp => Some(zc::ImageFormat::WebP),
        OutputImageFormat::Avif => Some(zc::ImageFormat::Avif),
        OutputImageFormat::Jxl => Some(zc::ImageFormat::Jxl),
        OutputImageFormat::Keep => None,
    }
}

fn preset_target_info(preset: &EncoderPreset) -> (Option<zc::ImageFormat>, Option<&'static str>) {
    match preset {
        EncoderPreset::Lodepng { .. } => (
            Some(zc::ImageFormat::Png),
            if cfg!(all(feature = "lodepng", not(feature = "forbid-unsafe"))) {
                Some("lodepng")
            } else if cfg!(feature = "zen-codecs") {
                Some("zenpng")
            } else {
                None
            },
        ),
        EncoderPreset::Pngquant { .. } => (
            Some(zc::ImageFormat::Png),
            Some(if cfg!(all(feature = "c-codecs", not(feature = "forbid-c"))) {
                "pngquant"
            } else {
                "zenpng"
            }),
        ),
        EncoderPreset::Libpng { .. } => (
            Some(zc::ImageFormat::Png),
            if cfg!(all(feature = "c-codecs", not(feature = "forbid-c"))) {
                Some("libpng")
            } else {
                None
            },
        ),
        EncoderPreset::Mozjpeg { .. } => (
            Some(zc::ImageFormat::Jpeg),
            Some(if cfg!(all(feature = "c-codecs", not(feature = "forbid-c"))) {
                "mozjpeg"
            } else {
                "mozjpeg-rs"
            }),
        ),
        EncoderPreset::LibjpegTurbo { .. } => (Some(zc::ImageFormat::Jpeg), None),
        EncoderPreset::WebPLossy { .. } | EncoderPreset::WebPLossless => {
            (Some(zc::ImageFormat::WebP), None)
        }
        EncoderPreset::Gif => (Some(zc::ImageFormat::Gif), Some("zengif")),
        EncoderPreset::Format { format, .. } => (output_format_to_zencodec(*format), None),
        EncoderPreset::Auto { .. } => (None, None),
    }
}

fn enrich_encode_denied_with_target(
    c: &Context,
    target_fmt: Option<zc::ImageFormat>,
    explicit_codec: Option<&'static str>,
    err: FlowError,
) -> FlowError {
    if err.kind != ErrorKind::CodecDisabledError || err.details.is_some() {
        return err;
    }
    let mut details =
        ErrorDetails::new(err.category().to_imageflow_category_code()).with_direction("encode");

    if let Some(fmt) = target_fmt {
        let fmt_name = format_name(fmt);
        details = details.with_format(fmt_name);
        let library_has = EnabledCodecs::default()
            .encoders
            .iter()
            .any(|e| e.is_v1_selectable() && e.zencodec_format() == fmt);
        if !library_has {
            return err.with_details(details.with_reason("format_unsupported"));
        }
        let format_denied_by_policy = c
            .current_security()
            .codec_restrictions
            .as_deref()
            .and_then(|r| r.encode_formats.as_ref())
            .is_some_and(|list| {
                let vocab = RestrictionVocab::new();
                expand_allow_deny(list, ListDomain::Format, "encode_formats", &vocab)
                    .is_ok_and(|expanded| !expanded.permits(fmt_name))
            });
        if format_denied_by_policy {
            return err.with_details(details.with_reason("format_denied"));
        }
        details = details.with_reason("codec_denied");
        if let Some(codec) = explicit_codec {
            details = details.with_codec(codec);
        }
        err.with_details(details)
    } else {
        err.with_details(details.with_reason("codec_denied"))
    }
}

/// Attach accurate structured [`ErrorDetails`] to `CodecDisabledError` failures
/// during encoder creation when the concrete target [`OutputImageFormat`] has
/// already been resolved (e.g. from `EncoderPreset::Auto` or `Format::Keep`).
pub(crate) fn enrich_encode_denied_for_format(
    c: &Context,
    format: OutputImageFormat,
    err: FlowError,
) -> FlowError {
    enrich_encode_denied_with_target(c, output_format_to_zencodec(format), None, err)
}

/// Attach accurate structured [`ErrorDetails`] to `CodecDisabledError` failures
/// during encoder creation, distinguishing `format_unsupported`, `format_denied`,
/// and `codec_denied` with `format`, optional `codec`, and `direction: "encode"`.
pub(crate) fn enrich_encode_denied_error(
    c: &Context,
    preset: &EncoderPreset,
    err: FlowError,
) -> FlowError {
    let (target_fmt, explicit_codec) = preset_target_info(preset);
    enrich_encode_denied_with_target(c, target_fmt, explicit_codec, err)
}

pub(crate) fn format_presets_map() -> BTreeMap<String, Vec<String>> {
    let mut map = BTreeMap::new();
    map.insert(
        "@web_classic".to_owned(),
        WEB_CLASSIC_FORMATS.iter().map(|&s| s.to_owned()).collect(),
    );
    map.insert(
        "@web_modern".to_owned(),
        WEB_MODERN_FORMATS.iter().map(|&s| s.to_owned()).collect(),
    );
    map
}

pub(crate) fn codec_presets_map() -> BTreeMap<String, Vec<String>> {
    BTreeMap::new()
}

fn build_formats_and_codecs(
    active_codecs: &EnabledCodecs,
) -> (BTreeMap<String, FormatCapability>, BTreeMap<String, CodecCapability>) {
    let library_codecs = EnabledCodecs::default();

    // Collect every format that has at least one compiled decoder or v1-selectable encoder.
    let mut library_formats: BTreeMap<&'static str, zc::ImageFormat> = BTreeMap::new();
    for d in library_codecs.decoders.iter() {
        let f = d.zencodec_format();
        if f != zc::ImageFormat::Unknown {
            library_formats.insert(format_name(f), f);
        }
    }
    for e in library_codecs.encoders.iter() {
        if !e.is_v1_selectable() {
            continue;
        }
        let f = e.zencodec_format();
        if f != zc::ImageFormat::Unknown {
            library_formats.insert(format_name(f), f);
        }
    }

    let mut formats = BTreeMap::new();
    for (_name, fmt) in library_formats {
        let Some(def) = fmt.definition() else {
            continue;
        };
        let decoders: Vec<String> = active_codecs
            .decoders
            .iter()
            .filter(|d| d.zencodec_format() == fmt)
            .map(|d| d.implementation_name().to_owned())
            .collect();
        let encoders: Vec<String> = active_codecs
            .encoders
            .iter()
            .filter(|e| e.is_v1_selectable() && e.zencodec_format() == fmt)
            .map(|e| e.implementation_name().to_owned())
            .collect();
        formats.insert(
            def.name.to_owned(),
            FormatCapability::new(
                def.display_name.to_owned(),
                def.preferred_extension.to_owned(),
                def.extensions.iter().map(|&s| s.to_owned()).collect(),
                def.preferred_mime_type.to_owned(),
                def.mime_types.iter().map(|&s| s.to_owned()).collect(),
                decoders,
                encoders,
            ),
        );
    }

    // Aggregate per-implementation codec capabilities scoped to `active_codecs`.
    // Seed all compiled codecs so callers can diff library vs context scope cleanly.
    let mut codecs: BTreeMap<String, CodecCapability> = BTreeMap::new();
    for &d in library_codecs.decoders.iter() {
        let name = d.implementation_name().to_owned();
        let entry = codecs.entry(name).or_insert_with(|| {
            CodecCapability::new(Vec::new(), Vec::new(), d.backend_name().to_owned())
        });
        if active_codecs.decoders.contains(&d) {
            let fmt = d.format_name().to_owned();
            if !entry.decode_formats.contains(&fmt) {
                entry.decode_formats.push(fmt);
            }
        }
    }
    for &e in library_codecs.encoders.iter() {
        if !e.is_v1_selectable() {
            continue;
        }
        let name = e.implementation_name().to_owned();
        let entry = codecs.entry(name).or_insert_with(|| {
            CodecCapability::new(Vec::new(), Vec::new(), e.backend_name().to_owned())
        });
        if active_codecs.encoders.contains(&e) {
            let fmt = e.format_name().to_owned();
            if !entry.encode_formats.contains(&fmt) {
                entry.encode_formats.push(fmt);
            }
        }
    }

    (formats, codecs)
}

/// Build `v1/capabilities` (static library baseline).
pub(crate) fn build_library_capabilities() -> Result<CapabilitiesV1Response> {
    let library_codecs = EnabledCodecs::default();
    let (formats, codecs) = build_formats_and_codecs(&library_codecs);
    let runtime_version = Context::get_version_info_static().map_err(|e| e.at(here!()))?;
    let querystring_keys = imageflow_riapi::ir4::get_query_string_keys_by_backend();

    Ok(CapabilitiesV1Response::new(
        AbiVersion { major: ABI_VER_MAJOR, minor: ABI_VER_MINOR },
        runtime_version,
        format_presets_map(),
        codec_presets_map(),
        formats,
        codecs,
        querystring_keys,
    ))
}

/// Build `v1/context/capabilities` (context-effective state).
pub(crate) fn build_context_capabilities(
    context: &Context,
) -> Result<ContextCapabilitiesV1Response> {
    let active_codecs = context.effective_codecs();
    let (formats, codecs) = build_formats_and_codecs(&active_codecs);
    let runtime_version = Context::get_version_info_static().map_err(|e| e.at(here!()))?;
    let querystring_keys = imageflow_riapi::ir4::get_query_string_keys_by_backend();

    Ok(ContextCapabilitiesV1Response::new(
        AbiVersion { major: ABI_VER_MAJOR, minor: ABI_VER_MINOR },
        runtime_version,
        format_presets_map(),
        codec_presets_map(),
        formats,
        codecs,
        querystring_keys,
        context.current_security().clone(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ErrorCategory, FlowError};
    use imageflow_types as s;
    use imageflow_types::json_messages::{
        ContextCapabilityScope, LibraryCapabilityScope, MAX_SAFE_JSON_INT,
    };
    use imageflow_types::ExecutionSecurity;

    fn make_ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let size = (16 + compat.len() * 4) as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(b"ftyp");
        out.extend_from_slice(major);
        out.extend_from_slice(&0u32.to_be_bytes());
        for c in compat {
            out.extend_from_slice(*c);
        }
        out
    }

    fn make_tiff_with_ifd0_at(ifd_offset: u32, tags: &[u16]) -> Vec<u8> {
        let end = (ifd_offset as usize) + 2 + tags.len() * 12 + 4;
        let mut buf = vec![0u8; end];
        buf[0..4].copy_from_slice(&[b'I', b'I', 42, 0]);
        buf[4..8].copy_from_slice(&ifd_offset.to_le_bytes());
        let off = ifd_offset as usize;
        buf[off..off + 2].copy_from_slice(&(tags.len() as u16).to_le_bytes());
        for (i, &tag) in tags.iter().enumerate() {
            let e = off + 2 + i * 12;
            buf[e..e + 2].copy_from_slice(&tag.to_le_bytes());
        }
        buf
    }

    /// Encode a tiny valid 8x8 RGBA PNG in memory using an unrestricted context.
    fn make_test_png() -> Vec<u8> {
        let mut ctx = Context::create().unwrap();
        let req = s::Build001 {
            builder_config: None,
            io: vec![s::IoObject {
                io_id: 1,
                direction: s::IoDirection::Out,
                io: s::IoEnum::OutputBuffer,
            }],
            framewise: s::Framewise::Steps(vec![
                s::Node::CreateCanvas {
                    format: s::PixelFormat::Bgra32,
                    w: 16,
                    h: 16,
                    color: s::Color::Srgb(s::ColorSrgb::Hex("ff0088ff".to_owned())),
                },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: Some(false) },
                },
            ]),
        };
        ctx.build_inner(req).unwrap();
        ctx.take_output_buffer(1).unwrap()
    }

    #[test]
    fn fast_sniff_identifies_web_formats_and_real_avif_within_64_bytes() {
        assert_eq!(
            sniff_format_tiered(&[0xFF, 0xD8, 0xFF], false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Jpeg)
        );
        assert_eq!(
            sniff_format_tiered(
                &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A],
                false,
                false,
                false
            ),
            SniffOutcome::Detected(zc::ImageFormat::Png)
        );
        assert_eq!(
            sniff_format_tiered(b"GIF89a", false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Gif)
        );
        assert_eq!(
            sniff_format_tiered(b"RIFF\x00\x00\x00\x00WEBP", false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::WebP)
        );
        assert_eq!(
            sniff_format_tiered(b"BM", false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Bmp)
        );
        assert_eq!(
            sniff_format_tiered(&[0xFF, 0x0A], false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Jxl)
        );

        // Real `.avif` with `avif` major brand -> 12 bytes!
        let avif_major = make_ftyp(b"avif", &[b"mif1", b"miaf"]);
        assert_eq!(
            sniff_format_tiered(&avif_major[..12], false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Avif)
        );

        // Real `.avif` with `mif1` major brand + `avif` compat brand within 64 B.
        let avif_mif1 = make_ftyp(b"mif1", &[b"miaf", b"avif", b"MA1B"]);
        assert!(avif_mif1.len() <= FAST_SNIFF_BYTES);
        assert_eq!(
            sniff_format_tiered(&avif_mif1, false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Avif)
        );

        // Non-AVIF `mif1` + `heic` whose full ftyp box fits inside 24 B:
        // resolves to HEIC immediately with NO NeedsMoreBytes.
        let heic_mif1 = make_ftyp(b"mif1", &[b"miaf", b"heic"]);
        assert_eq!(
            sniff_format_tiered(&heic_mif1, false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Heic)
        );
    }

    #[test]
    fn truncated_oversized_ftyp_requests_exact_box_size_capped_at_512() {
        let mut compat: Vec<&[u8; 4]> = vec![b"miaf"; 16]; // 16 + 64 = 80 B before avif
        compat.push(b"avif"); // total ftyp box size = 84 B
        let full = make_ftyp(b"mif1", &compat);
        assert_eq!(full.len(), 84);

        // 64 B prefix hasn't reached `avif` yet -> asks for exact 84 B, NOT 4096 B.
        assert_eq!(
            sniff_format_tiered(&full[..64], false, false, false),
            SniffOutcome::NeedsMoreBytes { provisional: "isobmff", recommended_bytes: 84 }
        );
        // Full 84 B resolves to AVIF.
        assert_eq!(
            sniff_format_tiered(&full, false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Avif)
        );

        // Huge 1024-byte ftyp box caps recommended_bytes at MAX_FTYP_SNIFF_BYTES (512).
        let huge = make_ftyp(b"mif1", &vec![b"miaf"; 252]);
        assert_eq!(
            sniff_format_tiered(&huge[..64], false, false, false),
            SniffOutcome::NeedsMoreBytes {
                provisional: "isobmff",
                recommended_bytes: MAX_FTYP_SNIFF_BYTES,
            }
        );
    }

    #[test]
    fn tiff_variants_are_fast_by_default_and_pay_only_when_disambiguating() {
        let dng = make_tiff_with_ifd0_at(200, &[0x0100, 0x014A, 0xC612]);
        let raw = make_tiff_with_ifd0_at(200, &[0x0100, 0x014A]);
        let plain_tiff = make_tiff_with_ifd0_at(200, &[0x0100, 0x0101]);

        // Fast mode (`disambiguate_variants == false`): 4 bytes -> Tiff immediately!
        assert_eq!(
            sniff_format_tiered(&dng[..4], false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Tiff)
        );
        assert_eq!(
            sniff_format_tiered(&dng[..64], false, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Tiff)
        );

        // Deep mode (`disambiguate_variants == true`): 64 B prefix asks for 4096 B...
        assert_eq!(
            sniff_format_tiered(&dng[..64], true, false, false),
            SniffOutcome::NeedsMoreBytes {
                provisional: "tiff",
                recommended_bytes: DEEP_TIFF_SNIFF_BYTES,
            }
        );
        // ...and full buffer accurately separates DNG, RAW, and plain TIFF.
        assert_eq!(
            sniff_format_tiered(&dng, true, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Dng)
        );
        assert_eq!(
            sniff_format_tiered(&raw, true, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Raw)
        );
        assert_eq!(
            sniff_format_tiered(&plain_tiff, true, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Tiff)
        );

        // Non-TIFF (e.g. JPEG) still resolves in 3 B even when disambiguate_variants == true!
        assert_eq!(
            sniff_format_tiered(&[0xFF, 0xD8, 0xFF], true, true, true),
            SniffOutcome::Detected(zc::ImageFormat::Jpeg)
        );

        // Crafted 32-bit overflow offset does not panic.
        let overflow = [b'I', b'I', 42, 0, 0xFF, 0xFF, 0xFF, 0xFF];
        assert_eq!(
            sniff_format_tiered(&overflow, true, false, false),
            SniffOutcome::Detected(zc::ImageFormat::Tiff)
        );
    }

    #[test]
    fn svg_detection_is_opt_in_and_requests_1024_only_for_truncated_xml() {
        let truncated_xml = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>   ";
        assert_eq!(sniff_format_tiered(truncated_xml, false, false, false), SniffOutcome::Unknown);
        assert_eq!(
            sniff_format_tiered(truncated_xml, true, true, false),
            SniffOutcome::NeedsMoreBytes {
                provisional: "svg",
                recommended_bytes: DEEP_SVG_SNIFF_BYTES,
            }
        );
        assert_eq!(
            sniff_format_tiered(
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
                true,
                true,
                false
            ),
            SniffOutcome::Detected(zc::ImageFormat::Svg)
        );
    }

    #[test]
    fn codec_restrictions_validate_allow_vs_forward_compat_deny_and_normalize_idempotently() {
        // Unknown preset fails closed in both allow and deny.
        let mut bad_preset = CodecRestrictions::new();
        bad_preset.decode_formats = Some(AllowDenyList::allow_only(["@not_a_preset"]));
        assert!(intersect_codec_restrictions(None, Some(&bad_preset)).is_err());

        let mut bad_deny_preset = CodecRestrictions::new();
        bad_deny_preset.decode_formats = Some(AllowDenyList::deny_only(["@not_a_preset"]));
        assert!(intersect_codec_restrictions(None, Some(&bad_deny_preset)).is_err());

        // Deferred `@memory_safe` preset is rejected.
        let mut deferred_preset = CodecRestrictions::new();
        deferred_preset.decoders = Some(AllowDenyList::allow_only(["@memory_safe"]));
        assert!(intersect_codec_restrictions(None, Some(&deferred_preset)).is_err());

        // Domain-mismatched preset fails closed (`@web_classic` in decoders).
        let mut wrong_domain = CodecRestrictions::new();
        wrong_domain.decoders = Some(AllowDenyList::allow_only(["@web_classic"]));
        assert!(intersect_codec_restrictions(None, Some(&wrong_domain)).is_err());

        // Empty token fails in both allow and deny.
        let mut empty_deny = CodecRestrictions::new();
        empty_deny.decode_formats = Some(AllowDenyList::deny_only(["   "]));
        assert!(intersect_codec_restrictions(None, Some(&empty_deny)).is_err());

        // Unknown plain name in `allow` fails closed (catches typos).
        let mut typo = CodecRestrictions::new();
        typo.decode_formats = Some(AllowDenyList::allow_only(["jpge"]));
        assert!(intersect_codec_restrictions(None, Some(&typo)).is_err());

        // Unknown plain names in `deny` are tolerated for forward compatibility.
        let mut future_deny = CodecRestrictions::new();
        future_deny.decode_formats = Some(AllowDenyList::deny_only(["HEIC", "future_fmt"]));
        future_deny.decoders = Some(AllowDenyList::deny_only(["future_decoder", "libpng"]));
        let merged_future =
            intersect_codec_restrictions(None, Some(&future_deny)).unwrap().unwrap();
        assert_eq!(
            merged_future.decode_formats.as_ref().unwrap().deny,
            vec!["future_fmt".to_owned(), "heic".to_owned()]
        );
        assert_eq!(
            merged_future.decoders.as_ref().unwrap().deny,
            vec!["future_decoder".to_owned(), "libpng".to_owned()]
        );

        // One-sided vs two-sided normalization is idempotent: `deny` is subtracted
        // from `allow` on the very first application, so repeating it yields identical JSON.
        let mut overlap = CodecRestrictions::new();
        overlap.decode_formats = Some(AllowDenyList::allow_and_deny(["jpeg", "png"], ["png"]));
        let once = intersect_codec_restrictions(None, Some(&overlap)).unwrap().unwrap();
        let twice = intersect_codec_restrictions(Some(&once), Some(&overlap)).unwrap().unwrap();
        assert_eq!(once, twice);
        assert_eq!(once.decode_formats.as_ref().unwrap().allow, Some(vec!["jpeg".to_owned()]));
        assert_eq!(once.decode_formats.as_ref().unwrap().deny, vec!["png".to_owned()]);

        // Monotonic intersection: upper=@web_classic, lower=@web_modern => @web_classic minus gif.
        let mut upper = CodecRestrictions::new();
        upper.decode_formats = Some(AllowDenyList::allow_only(["@web_classic"]));
        let mut lower = CodecRestrictions::new();
        lower.decode_formats = Some(AllowDenyList::allow_and_deny(["@web_modern"], ["gif"]));
        let merged = intersect_codec_restrictions(Some(&upper), Some(&lower)).unwrap().unwrap();
        let allow = merged.decode_formats.as_ref().unwrap().allow.as_ref().unwrap();
        assert_eq!(allow, &vec!["jpeg".to_owned(), "png".to_owned(), "webp".to_owned()]);
    }

    #[test]
    fn static_vs_context_capabilities_bmp_reachability_and_error_details() {
        // 1. Static `v1/capabilities` works without a Context (`try_invoke_static`).
        let static_resp = crate::json::try_invoke_static("v1/capabilities", b"{}")
            .unwrap()
            .expect("v1/capabilities must be static");
        assert!(static_resp.status_2xx());
        let static_val: serde_json::Value =
            serde_json::from_slice(&static_resp.response_json).unwrap();
        assert!(static_val["data"].get("effective_security").is_none());
        assert!(static_val["data"]["formats"]["png"].get("supports_alpha").is_none());
        let static_ans: crate::json::JsonAnswer<CapabilitiesV1Response> =
            serde_json::from_slice(&static_resp.response_json).unwrap();
        assert_eq!(static_ans.data.scope, LibraryCapabilityScope::Library);
        assert_eq!(static_ans.data.abi_version, AbiVersion { major: 3, minor: 3 });
        assert!(static_ans.data.formats.contains_key("png"));
        assert!(static_ans.data.formats["png"].can_decode);
        assert!(static_ans.data.format_presets.contains_key("@web_classic"));
        assert!(static_ans.data.format_presets.contains_key("@web_modern"));
        assert!(static_ans.data.codec_presets.is_empty());

        // BMP is decodable, NOT v1-encodable (no OutputImageFormat::Bmp selector exists).
        if let Some(bmp) = static_ans.data.formats.get("bmp") {
            assert!(bmp.can_decode);
            assert!(!bmp.can_encode);
            assert!(bmp.encoders.is_empty());
        }
        if let Some(zb) = static_ans.data.codecs.get("zenbitmaps") {
            assert_eq!(zb.decode_formats, vec!["bmp".to_owned()]);
            assert!(zb.encode_formats.is_empty());
        }

        // 2. Contract check: EVERY format advertised with `can_encode: true` MUST be
        // selectable and encodable via a real `v1/build` request!
        for (fmt_id, cap) in &static_ans.data.formats {
            if !cap.can_encode {
                assert!(
                    cap.encoders.is_empty(),
                    "{fmt_id}: can_encode=false but encoders non-empty"
                );
                continue;
            }
            assert!(!cap.encoders.is_empty(), "{fmt_id}: can_encode=true but encoders empty");
            let out_fmt = OutputImageFormat::parse(fmt_id).unwrap_or_else(|| {
                panic!("advertised encodable format '{fmt_id}' has no OutputImageFormat")
            });
            let mut ctx = Context::create().unwrap();
            let req = s::Build001 {
                builder_config: None,
                io: vec![s::IoObject {
                    io_id: 1,
                    direction: s::IoDirection::Out,
                    io: s::IoEnum::OutputBuffer,
                }],
                framewise: s::Framewise::Steps(vec![
                    s::Node::CreateCanvas {
                        format: s::PixelFormat::Bgra32,
                        w: 16,
                        h: 16,
                        color: s::Color::Srgb(s::ColorSrgb::Hex("336699ff".to_owned())),
                    },
                    s::Node::Encode {
                        io_id: 1,
                        preset: s::EncoderPreset::Format {
                            format: out_fmt,
                            quality_profile: None,
                            quality_profile_dpr: None,
                            matte: None,
                            lossless: None,
                            allow: None,
                            encoder_hints: None,
                        },
                    },
                ]),
            };
            let job = ctx
                .build_inner(req)
                .unwrap_or_else(|e| panic!("failed encoding advertised format '{fmt_id}': {e}"));
            let enc = &job.encodes[0];
            assert!(
                cap.extensions.iter().any(|e| e == &enc.preferred_extension),
                "{fmt_id}: returned ext '{}' not in {:?}",
                enc.preferred_extension,
                cap.extensions
            );
            assert!(
                cap.mime_types.iter().any(|m| m == &enc.preferred_mime_type),
                "{fmt_id}: returned mime '{}' not in {:?}",
                enc.preferred_mime_type,
                cap.mime_types
            );
            let bytes = ctx.take_output_buffer(1).unwrap();
            assert!(!bytes.is_empty(), "{fmt_id}: encoded output was empty");
            match sniff_format_tiered(&bytes, false, false, false) {
                SniffOutcome::Detected(detected) => {
                    assert_eq!(format_name(detected), fmt_id.as_str());
                }
                other => panic!("{fmt_id}: encoded bytes failed sniff: {other:?}"),
            }
        }

        // 3. Lock a context to JPEG-only decode via `v1/context/restrict_security`.
        let mut ctx = Context::create().unwrap();
        let policy_json = serde_json::json!({
            "security": {
                "codec_restrictions": {
                    "decode_formats": { "allow": ["jpeg"] }
                }
            }
        });
        let (resp, res) =
            ctx.message("v1/context/restrict_security", policy_json.to_string().as_bytes());
        assert!(
            res.is_ok(),
            "restrict_security failed: {}",
            String::from_utf8_lossy(&resp.response_json)
        );
        let set_val: serde_json::Value = serde_json::from_slice(&resp.response_json).unwrap();
        assert!(set_val["data"].get("effective_security").is_some());
        assert!(set_val["data"].get("security").is_none());

        // 4. Static `v1/capabilities` is STILL the full library baseline!
        let (lib_resp, lib_res) = ctx.message("v1/capabilities", b"{}");
        assert!(lib_res.is_ok());
        let lib_ans: crate::json::JsonAnswer<CapabilitiesV1Response> =
            serde_json::from_slice(&lib_resp.response_json).unwrap();
        assert_eq!(lib_ans.data.scope, LibraryCapabilityScope::Library);
        assert!(lib_ans.data.formats["png"].can_decode);

        // 5. Context `v1/context/capabilities` reflects JPEG-only decode + required effective_security.
        let (ctx_resp, ctx_res) = ctx.message("v1/context/capabilities", b"{}");
        assert!(ctx_res.is_ok());
        let ctx_ans: crate::json::JsonAnswer<ContextCapabilitiesV1Response> =
            serde_json::from_slice(&ctx_resp.response_json).unwrap();
        assert_eq!(ctx_ans.data.scope, ContextCapabilityScope::Context);
        assert!(ctx_ans.data.formats["jpeg"].can_decode);
        assert!(!ctx_ans.data.formats["png"].can_decode);
        for (codec_name, codec_cap) in &ctx_ans.data.codecs {
            assert!(
                !codec_cap.decode_formats.iter().any(|f| f == "png"),
                "codec {codec_name} should not list png in context decode_formats"
            );
        }

        // 6. Direct `enabled_codecs` mutations after `set_trusted_policy` stay live (no stale cache).
        let (dec_before, _) = ctx.message("v1/schema/formats/v1/decodable", b"{}");
        let fmts_before: serde_json::Value =
            serde_json::from_slice(&dec_before.response_json).unwrap();
        assert_eq!(fmts_before["data"]["formats"].as_array().unwrap().len(), 1);
        assert_eq!(fmts_before["data"]["formats"][0]["format"], "jpeg");

        ctx.enabled_codecs.decoders.clear();
        let (ctx_after, _) = ctx.message("v1/context/capabilities", b"{}");
        let ctx_after_ans: crate::json::JsonAnswer<ContextCapabilitiesV1Response> =
            serde_json::from_slice(&ctx_after.response_json).unwrap();
        assert!(!ctx_after_ans.data.formats["jpeg"].can_decode);
    }

    #[test]
    fn decode_and_encode_denials_emit_accurate_trimmed_error_details() {
        let png = make_test_png();

        // 1. Format-level decode denial -> reason="format_denied", direction="decode", no `kind`/`category`.
        let mut ctx = Context::create().unwrap();
        ctx.add_copied_input_buffer(0, &png).unwrap();
        let deny_fmt = serde_json::json!({
            "io_id": 0,
            "security": {
                "codec_restrictions": {
                    "decode_formats": { "allow": ["jpeg"] }
                }
            }
        });
        let (resp, res) = ctx.message("v1/get_image_info", deny_fmt.to_string().as_bytes());
        assert!(res.is_err());
        let err_json: serde_json::Value = serde_json::from_slice(&resp.response_json).unwrap();
        assert_eq!(err_json["data"], "none");
        assert_eq!(err_json["error_details"]["category_code"], 4);
        assert_eq!(err_json["error_details"]["reason"], "format_denied");
        assert_eq!(err_json["error_details"]["format"], "png");
        assert_eq!(err_json["error_details"]["direction"], "decode");
        assert!(err_json["error_details"].get("kind").is_none());
        assert!(err_json["error_details"].get("category").is_none());

        // 2. Codec-level decode denial -> reason="codec_denied", direction="decode".
        let deny_codec = serde_json::json!({
            "io_id": 0,
            "security": {
                "codec_restrictions": {
                    "decoders": { "deny": ["zenpng", "libpng"] }
                }
            }
        });
        let (resp2, res2) = ctx.message("v1/get_image_info", deny_codec.to_string().as_bytes());
        assert!(res2.is_err());
        let err2: serde_json::Value = serde_json::from_slice(&resp2.response_json).unwrap();
        assert_eq!(err2["error_details"]["reason"], "codec_denied");
        assert_eq!(err2["error_details"]["format"], "png");
        assert_eq!(err2["error_details"]["direction"], "decode");

        // 3. Unsupported format (HEIC) -> reason="format_unsupported", format="heic".
        let heic = make_ftyp(b"heic", &[b"mif1"]);
        ctx.add_copied_input_buffer(1, &heic).unwrap();
        let (resp3, res3) = ctx.message("v1/get_image_info", br#"{"io_id": 1}"#);
        assert!(res3.is_err());
        let err3: serde_json::Value = serde_json::from_slice(&resp3.response_json).unwrap();
        assert_eq!(err3["error_details"]["reason"], "format_unsupported");
        assert_eq!(err3["error_details"]["format"], "heic");
        assert_eq!(err3["error_details"]["direction"], "decode");

        // 4. Input byte limit -> reason="input_bytes_exceeded" with limit/actual.
        let small_limit = serde_json::json!({
            "io_id": 0,
            "security": { "max_input_file_bytes": 16 }
        });
        let (resp4, res4) = ctx.message("v1/get_image_info", small_limit.to_string().as_bytes());
        assert!(res4.is_err());
        let err4: serde_json::Value = serde_json::from_slice(&resp4.response_json).unwrap();
        assert_eq!(err4["error_details"]["reason"], "input_bytes_exceeded");
        assert_eq!(err4["error_details"]["direction"], "decode");
        assert_eq!(err4["error_details"]["limit"], 16);
        assert_eq!(err4["error_details"]["actual"], png.len() as u64);

        // 5. `ErrorDetails::with_limit_actual` caps integers at MAX_SAFE_JSON_INT (2^53 - 1).
        let capped = ErrorDetails::new(3).with_limit_actual(u64::MAX, MAX_SAFE_JSON_INT + 100);
        assert_eq!(capped.limit, Some(MAX_SAFE_JSON_INT));
        assert_eq!(capped.actual, Some(MAX_SAFE_JSON_INT));
    }

    #[test]
    fn encode_denial_distinguishes_format_denied_from_codec_denied_and_scopes_cleanly() {
        let mut ctx = Context::create().unwrap();

        let build_req = |io_id: i32, security: Option<ExecutionSecurity>| s::Build001 {
            builder_config: security.map(|s| s::Build001Config {
                graph_recording: None,
                security: Some(s),
                job_options: None,
            }),
            io: vec![s::IoObject {
                io_id,
                direction: s::IoDirection::Out,
                io: s::IoEnum::OutputBuffer,
            }],
            framewise: s::Framewise::Steps(vec![
                s::Node::CreateCanvas {
                    format: s::PixelFormat::Bgra32,
                    w: 8,
                    h: 8,
                    color: s::Color::Srgb(s::ColorSrgb::Hex("00ff00ff".to_owned())),
                },
                s::Node::Encode {
                    io_id,
                    preset: s::EncoderPreset::Lodepng { maximum_deflate: Some(false) },
                },
            ]),
        };

        // Job 1 denies PNG *format* -> reason="format_denied", format="png", direction="encode".
        let mut deny_png_fmt = CodecRestrictions::new();
        deny_png_fmt.encode_formats = Some(AllowDenyList::deny_only(["png"]));
        let mut sec1 = ExecutionSecurity::unspecified();
        sec1.codec_restrictions = Some(Box::new(deny_png_fmt));

        let (resp1, res1) =
            ctx.message("v1/build", &serde_json::to_vec(&build_req(1, Some(sec1))).unwrap());
        assert!(res1.is_err());
        let err1: serde_json::Value = serde_json::from_slice(&resp1.response_json).unwrap();
        assert_eq!(err1["data"], "none");
        assert_eq!(err1["error_details"]["reason"], "format_denied");
        assert_eq!(err1["error_details"]["format"], "png");
        assert_eq!(err1["error_details"]["direction"], "encode");
        assert!(err1["error_details"].get("codec").is_none());

        // Job 2 denies the target PNG codec (`lodepng` when enabled, else `zenpng`)
        // -> reason="codec_denied", format="png", codec=<target>.
        let target_png_codec = if cfg!(all(feature = "lodepng", not(feature = "forbid-unsafe"))) {
            "lodepng"
        } else {
            "zenpng"
        };
        let mut deny_png_codec = CodecRestrictions::new();
        deny_png_codec.encoders = Some(AllowDenyList::deny_only([target_png_codec]));
        let mut sec2 = ExecutionSecurity::unspecified();
        sec2.codec_restrictions = Some(Box::new(deny_png_codec));

        let (resp2, res2) =
            ctx.message("v1/build", &serde_json::to_vec(&build_req(2, Some(sec2))).unwrap());
        assert!(res2.is_err());
        let err2: serde_json::Value = serde_json::from_slice(&resp2.response_json).unwrap();
        assert_eq!(err2["error_details"]["reason"], "codec_denied");
        assert_eq!(err2["error_details"]["format"], "png");
        assert_eq!(err2["error_details"]["codec"], target_png_codec);
        assert_eq!(err2["error_details"]["direction"], "encode");

        // Job 3 with no inline restriction succeeds cleanly (no leak!).
        let (_resp3, res3) =
            ctx.message("v1/build", &serde_json::to_vec(&build_req(3, None)).unwrap());
        assert!(res3.is_ok());
    }

    #[test]
    fn operation_timed_out_and_cancelled_abi_mappings_and_envelope() {
        let timed_out = FlowError::from(enough::StopReason::TimedOut);
        assert_eq!(timed_out.kind, ErrorKind::OperationTimedOut);
        assert_eq!(timed_out.category(), ErrorCategory::OperationTimedOut);
        assert_eq!(timed_out.category().to_imageflow_category_code(), 22);
        assert_eq!(timed_out.category().http_status_code(), 504);
        assert_eq!(timed_out.category().process_exit_code(), 124);

        let resp = crate::JsonResponse::from_flow_error(&timed_out);
        assert_eq!(resp.status_code, 504);
        let parsed: serde_json::Value = serde_json::from_slice(&resp.response_json).unwrap();
        assert_eq!(parsed["data"], "none");
        assert_eq!(parsed["error_details"]["category_code"], 22);
        assert_eq!(parsed["error_details"]["reason"], "timed_out");
        assert!(parsed["error_details"].get("category").is_none());
        assert!(parsed["error_details"].get("kind").is_none());

        let cancelled = FlowError::from(enough::StopReason::Cancelled);
        assert_eq!(cancelled.category().to_imageflow_category_code(), 21);
        assert_eq!(cancelled.category().http_status_code(), 499);
        assert_eq!(cancelled.category().process_exit_code(), 130);
        assert_eq!(cancelled.to_error_details().reason.as_deref(), Some("cancelled"));
    }

    #[cfg(feature = "json-schema")]
    #[test]
    fn json_schema_catalog_includes_new_endpoints_error_envelope_and_safe_int_bounds() {
        let resp = crate::json::try_invoke_static("v1/schema/json/latest/v1/all", b"{}")
            .unwrap()
            .expect("v1/schema/json/latest/v1/all enabled");
        assert!(resp.status_2xx());
        let val: serde_json::Value = serde_json::from_slice(&resp.response_json).unwrap();
        let schemas = val["data"]["schemas"].as_object().unwrap();
        for route in [
            "v1/build",
            "v1/execute",
            "v1/tell_decoder",
            "v1/get_image_info",
            "v1/get_scaled_image_info",
            "v1/estimate",
            "v1/capabilities",
            "v1/context/capabilities",
            "v1/context/restrict_security",
        ] {
            assert!(schemas.contains_key(route), "missing {route} in v1/all catalog");
        }
        let err_schema = &val["data"]["error_schema"];
        assert_eq!(err_schema["$defs"]["ErrorDataNone"]["enum"], serde_json::json!(["none"]));
        let limit_prop = &err_schema["$defs"]["ErrorDetails"]["properties"]["limit"];
        assert_eq!(limit_prop["format"], "int64");
        assert_eq!(limit_prop["minimum"], 0);
        assert_eq!(limit_prop["maximum"], MAX_SAFE_JSON_INT);
        let actual_prop = &err_schema["$defs"]["ErrorDetails"]["properties"]["actual"];
        assert_eq!(actual_prop["format"], "int64");
        assert_eq!(actual_prop["minimum"], 0);
        assert_eq!(actual_prop["maximum"], MAX_SAFE_JSON_INT);
    }

    #[cfg(feature = "forbid-c")]
    #[test]
    fn forbid_c_overrides_c_codecs_and_excludes_all_c_implementations() {
        let caps = build_library_capabilities().unwrap();
        for c_codec in ["mozjpeg", "libpng", "libwebp", "pngquant"] {
            assert!(
                !caps.codecs.contains_key(c_codec),
                "forbid-c must exclude C codec `{c_codec}` even when c-codecs is also enabled"
            );
        }
    }

    #[cfg(feature = "forbid-unsafe")]
    #[test]
    fn forbid_unsafe_excludes_all_c_and_lodepng_codecs_and_routes_lodepng_preset_to_zenpng() {
        let caps = build_library_capabilities().unwrap();
        for excluded in ["mozjpeg", "libpng", "libwebp", "pngquant", "lodepng"] {
            assert!(
                !caps.codecs.contains_key(excluded),
                "forbid-unsafe must exclude `{excluded}` even when c-codecs or lodepng is enabled"
            );
        }
        #[cfg(feature = "zen-codecs")]
        {
            assert!(caps.codecs.contains_key("zenpng"));
            let png = make_test_png();
            assert!(png.starts_with(b"\x89PNG"));
        }
    }

    #[test]
    fn auto_preset_denial_includes_resolved_format_and_zen_jpeg_falls_back_when_mozjpeg_rs_denied()
    {
        use imageflow_types::{
            Build001, Build001Config, Color, ColorSrgb, EncoderHints, EncoderPreset,
            ExecutionSecurity, Framewise, IoDirection, IoEnum, IoObject, JpegEncoderHints,
            JpegEncoderStyle, Node, OutputImageFormat, PixelFormat,
        };

        // 1. Auto preset resolving to PNG when PNG encoding is denied must emit format="png".
        let mut ctx = Context::create().unwrap();
        let mut deny_png = CodecRestrictions::new();
        deny_png.encode_formats = Some(AllowDenyList::deny_only(["png"]));
        let mut sec = ExecutionSecurity::unspecified();
        sec.codec_restrictions = Some(Box::new(deny_png));

        let mut allow_png = imageflow_types::AllowedFormats::none();
        allow_png.png = Some(true);
        let auto_req = Build001 {
            io: vec![IoObject { io_id: 1, direction: IoDirection::Out, io: IoEnum::OutputBuffer }],
            framewise: Framewise::Steps(vec![
                Node::CreateCanvas {
                    w: 4,
                    h: 4,
                    format: PixelFormat::Bgra32,
                    color: Color::Srgb(ColorSrgb::Hex("ff0000ff".to_owned())),
                },
                Node::Encode {
                    io_id: 1,
                    preset: EncoderPreset::Auto {
                        quality_profile: imageflow_types::QualityProfile::Percent(85.0),
                        quality_profile_dpr: None,
                        matte: None,
                        lossless: None,
                        allow: Some(allow_png),
                    },
                },
            ]),
            builder_config: Some(Build001Config {
                security: Some(sec),
                graph_recording: None,
                job_options: None,
            }),
        };
        let (resp, res) = ctx.message("v1/build", &serde_json::to_vec(&auto_req).unwrap());
        assert!(res.is_err());
        let parsed: serde_json::Value = serde_json::from_slice(&resp.response_json).unwrap();
        assert_eq!(parsed["error_details"]["reason"], "format_denied");
        assert_eq!(parsed["error_details"]["format"], "png");
        assert_eq!(parsed["error_details"]["direction"], "encode");

        // 2. On zen-only builds, denying `mozjpeg-rs` still lets `Format { format: Jpeg }`
        //    succeed by falling back to `zenjpeg`, matching `v1/capabilities`.
        #[cfg(all(feature = "zen-codecs", any(not(feature = "c-codecs"), feature = "forbid-c")))]
        {
            let mut ctx_fb = Context::create().unwrap();
            let mut deny_moz = CodecRestrictions::new();
            deny_moz.encoders = Some(AllowDenyList::deny_only(["mozjpeg-rs"]));
            let mut sec_fb = ExecutionSecurity::unspecified();
            sec_fb.codec_restrictions = Some(Box::new(deny_moz));

            let jpeg_req = Build001 {
                io: vec![IoObject {
                    io_id: 1,
                    direction: IoDirection::Out,
                    io: IoEnum::OutputBuffer,
                }],
                framewise: Framewise::Steps(vec![
                    Node::CreateCanvas {
                        w: 8,
                        h: 8,
                        format: PixelFormat::Bgra32,
                        color: Color::Srgb(ColorSrgb::Hex("336699ff".to_owned())),
                    },
                    Node::Encode {
                        io_id: 1,
                        preset: EncoderPreset::Format {
                            format: OutputImageFormat::Jpeg,
                            quality_profile: None,
                            quality_profile_dpr: None,
                            matte: None,
                            lossless: None,
                            allow: None,
                            encoder_hints: None,
                        },
                    },
                ]),
                builder_config: Some(Build001Config {
                    security: Some(sec_fb),
                    graph_recording: None,
                    job_options: None,
                }),
            };
            let (_resp_fb, res_fb) =
                ctx_fb.message("v1/build", &serde_json::to_vec(&jpeg_req).unwrap());
            assert!(res_fb.is_ok(), "Format Jpeg should fall back to zenjpeg: {res_fb:?}");
            let out = ctx_fb.take_output_buffer(1).unwrap();
            assert!(out.starts_with(&[0xFF, 0xD8, 0xFF]));
        }

        // 3. On c-codecs builds, denying JPEG encoding rejects `LibjpegTurbo` classic path,
        //    and denying `lodepng` rejects `Pngquant` (which delegates PNG writing to lodepng).
        #[cfg(all(feature = "c-codecs", not(feature = "forbid-c")))]
        {
            let mut ctx_c = Context::create().unwrap();
            let mut deny_jpg = CodecRestrictions::new();
            deny_jpg.encode_formats = Some(AllowDenyList::deny_only(["jpeg"]));
            let mut sec_c = ExecutionSecurity::unspecified();
            sec_c.codec_restrictions = Some(Box::new(deny_jpg));

            let classic_req = Build001 {
                io: vec![IoObject {
                    io_id: 1,
                    direction: IoDirection::Out,
                    io: IoEnum::OutputBuffer,
                }],
                framewise: Framewise::Steps(vec![
                    Node::CreateCanvas {
                        w: 8,
                        h: 8,
                        format: PixelFormat::Bgra32,
                        color: Color::Srgb(ColorSrgb::Hex("336699ff".to_owned())),
                    },
                    Node::Encode {
                        io_id: 1,
                        preset: EncoderPreset::Format {
                            format: OutputImageFormat::Jpeg,
                            quality_profile: None,
                            quality_profile_dpr: None,
                            matte: None,
                            lossless: None,
                            allow: None,
                            encoder_hints: Some(EncoderHints {
                                jpeg: Some(JpegEncoderHints {
                                    quality: Some(85.0),
                                    progressive: Some(false),
                                    mimic: Some(JpegEncoderStyle::LibjpegTurbo),
                                }),
                                png: None,
                                webp: None,
                                gif: None,
                            }),
                        },
                    },
                ]),
                builder_config: Some(Build001Config {
                    security: Some(sec_c),
                    graph_recording: None,
                    job_options: None,
                }),
            };
            let (resp_c, res_c) =
                ctx_c.message("v1/build", &serde_json::to_vec(&classic_req).unwrap());
            assert!(res_c.is_err(), "LibjpegTurbo must honor denied JPEG encoding");
            let parsed_c: serde_json::Value =
                serde_json::from_slice(&resp_c.response_json).unwrap();
            assert_eq!(parsed_c["error_details"]["reason"], "format_denied");
            assert_eq!(parsed_c["error_details"]["format"], "jpeg");

            // Denying lodepng must also block C pngquant (which invokes LodepngEncoder).
            let mut ctx_pq = Context::create().unwrap();
            let mut deny_lode = CodecRestrictions::new();
            deny_lode.encoders = Some(AllowDenyList::deny_only(["lodepng"]));
            let mut sec_pq = ExecutionSecurity::unspecified();
            sec_pq.codec_restrictions = Some(Box::new(deny_lode));
            let pq_req = Build001 {
                io: vec![IoObject {
                    io_id: 1,
                    direction: IoDirection::Out,
                    io: IoEnum::OutputBuffer,
                }],
                framewise: Framewise::Steps(vec![
                    Node::CreateCanvas {
                        w: 8,
                        h: 8,
                        format: PixelFormat::Bgra32,
                        color: Color::Srgb(ColorSrgb::Hex("336699ff".to_owned())),
                    },
                    Node::Encode {
                        io_id: 1,
                        preset: EncoderPreset::Pngquant {
                            speed: None,
                            quality: Some(80),
                            minimum_quality: None,
                            maximum_deflate: None,
                        },
                    },
                ]),
                builder_config: Some(Build001Config {
                    security: Some(sec_pq),
                    graph_recording: None,
                    job_options: None,
                }),
            };
            let (_resp_pq, res_pq) =
                ctx_pq.message("v1/build", &serde_json::to_vec(&pq_req).unwrap());
            assert!(res_pq.is_err(), "C pngquant must fail when lodepng is denied");
        }
    }

    #[test]
    fn format_aliases_normalize_in_allow_and_deny_and_report_unrecognized_deny_tokens() {
        // Every extension registered in zencodec normalizes to its canonical format name.
        for def in zc::ImageFormatRegistry::common().formats() {
            for &ext in def.extensions {
                let mut r = CodecRestrictions::new();
                r.decode_formats = Some(AllowDenyList::deny_only([ext]));
                let merged = intersect_codec_restrictions(None, Some(&r)).unwrap().unwrap();
                assert!(
                    merged.decode_formats.as_ref().unwrap().deny.contains(&def.name.to_owned()),
                    "extension '{ext}' did not normalize to canonical format '{}'",
                    def.name
                );
                assert!(
                    collect_unrecognized_deny_tokens(&r).is_empty(),
                    "known extension '{ext}' must not appear in unrecognized_deny"
                );
            }
        }

        // `deny: ["jpg"]` actually blocks JPEG decoding and `allow: ["JPG"]` permits it.
        let mut ctx = Context::create().unwrap();
        let req = serde_json::json!({
            "security": {
                "codec_restrictions": {
                    "decode_formats": { "deny": ["JPG", "future_fmt"] },
                    "encoders": { "deny": ["nonexistent_enc"] }
                }
            }
        });
        let (resp, res) = ctx.message("v1/context/restrict_security", req.to_string().as_bytes());
        assert!(res.is_ok());
        let parsed: crate::json::JsonAnswer<
            imageflow_types::json_messages::RestrictSecurityV1Response,
        > = serde_json::from_slice(&resp.response_json).unwrap();
        assert_eq!(
            parsed.data.unrecognized_deny,
            vec!["future_fmt".to_owned(), "nonexistent_enc".to_owned()]
        );
        let deny_list = &parsed
            .data
            .effective_security
            .codec_restrictions
            .as_ref()
            .unwrap()
            .decode_formats
            .as_ref()
            .unwrap()
            .deny;
        assert!(deny_list.contains(&"jpeg".to_owned()));
        assert!(!ctx.effective_codecs().decoders.iter().any(|d| d.format_name() == "jpeg"));
    }

    #[test]
    fn capabilities_can_encode_always_matches_format_dispatch_under_every_single_encoder_denial() {
        let lib = build_library_capabilities().unwrap();
        let mut all_encoders: Vec<String> = lib
            .codecs
            .iter()
            .filter(|(_, c)| !c.encode_formats.is_empty())
            .map(|(name, _)| name.clone())
            .collect();
        all_encoders.sort();

        for denied in &all_encoders {
            let mut ctx = Context::create().unwrap();
            let mut r = CodecRestrictions::new();
            r.encoders = Some(AllowDenyList::deny_only([denied.as_str()]));
            let mut sec = ExecutionSecurity::unspecified();
            sec.codec_restrictions = Some(Box::new(r));
            ctx.set_trusted_policy(sec).unwrap();

            let caps = build_context_capabilities(&ctx).unwrap();
            for (fmt_id, cap) in &caps.formats {
                let Some(out_fmt) = OutputImageFormat::parse(fmt_id) else {
                    continue;
                };
                let mut job_ctx = Context::create().unwrap();
                let mut r2 = CodecRestrictions::new();
                r2.encoders = Some(AllowDenyList::deny_only([denied.as_str()]));
                let mut sec2 = ExecutionSecurity::unspecified();
                sec2.codec_restrictions = Some(Box::new(r2));
                job_ctx.set_trusted_policy(sec2).unwrap();

                let req = s::Build001 {
                    builder_config: None,
                    io: vec![s::IoObject {
                        io_id: 1,
                        direction: s::IoDirection::Out,
                        io: s::IoEnum::OutputBuffer,
                    }],
                    framewise: s::Framewise::Steps(vec![
                        s::Node::CreateCanvas {
                            format: s::PixelFormat::Bgra32,
                            w: 4,
                            h: 4,
                            color: s::Color::Srgb(s::ColorSrgb::Hex("224466ff".to_owned())),
                        },
                        s::Node::Encode {
                            io_id: 1,
                            preset: s::EncoderPreset::Format {
                                format: out_fmt,
                                quality_profile: None,
                                quality_profile_dpr: None,
                                matte: None,
                                lossless: None,
                                allow: None,
                                encoder_hints: None,
                            },
                        },
                    ]),
                };
                let result = job_ctx.build_inner(req);
                if cap.can_encode {
                    assert!(
                        result.is_ok(),
                        "with encoder '{denied}' denied, v1/context/capabilities advertised '{fmt_id}' can_encode=true (encoders={:?}) but Format encode failed: {result:?}",
                        cap.encoders
                    );
                } else {
                    assert!(
                        result.is_err(),
                        "with encoder '{denied}' denied, v1/context/capabilities advertised '{fmt_id}' can_encode=false but Format encode succeeded"
                    );
                }
            }
        }
    }

    #[test]
    fn auto_preset_avoids_denied_formats_and_falls_back_cleanly() {
        // 1. Alpha image with WebP denied under modern_web_safe -> Auto picks PNG!
        let mut ctx = Context::create().unwrap();
        let mut r = CodecRestrictions::new();
        r.encode_formats = Some(AllowDenyList::deny_only(["webp"]));
        let mut sec = ExecutionSecurity::unspecified();
        sec.codec_restrictions = Some(Box::new(r));
        ctx.set_trusted_policy(sec).unwrap();

        let alpha_req = s::Build001 {
            builder_config: None,
            io: vec![s::IoObject {
                io_id: 1,
                direction: s::IoDirection::Out,
                io: s::IoEnum::OutputBuffer,
            }],
            framewise: s::Framewise::Steps(vec![
                s::Node::CreateCanvas {
                    format: s::PixelFormat::Bgra32,
                    w: 8,
                    h: 8,
                    color: s::Color::Srgb(s::ColorSrgb::Hex("ff000080".to_owned())),
                },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Auto {
                        quality_profile: s::QualityProfile::Good,
                        quality_profile_dpr: None,
                        matte: None,
                        lossless: None,
                        allow: Some(s::AllowedFormats::modern_web_safe()),
                    },
                },
            ]),
        };
        let res =
            ctx.build_inner(alpha_req).expect("Auto should fall back from denied WebP to PNG");
        assert_eq!(res.encodes[0].preferred_extension, "png");
        let out = ctx.take_output_buffer(1).unwrap();
        assert!(out.starts_with(b"\x89PNG"));

        // 2. Opaque image with JPEG denied under modern_web_safe -> Auto falls back to WebP!
        let mut ctx2 = Context::create().unwrap();
        let mut r2 = CodecRestrictions::new();
        r2.encode_formats = Some(AllowDenyList::deny_only(["jpeg"]));
        let mut sec2 = ExecutionSecurity::unspecified();
        sec2.codec_restrictions = Some(Box::new(r2));
        ctx2.set_trusted_policy(sec2).unwrap();

        let opaque_req = s::Build001 {
            builder_config: None,
            io: vec![s::IoObject {
                io_id: 1,
                direction: s::IoDirection::Out,
                io: s::IoEnum::OutputBuffer,
            }],
            framewise: s::Framewise::Steps(vec![
                s::Node::CreateCanvas {
                    format: s::PixelFormat::Bgra32,
                    w: 8,
                    h: 8,
                    color: s::Color::Srgb(s::ColorSrgb::Hex("336699ff".to_owned())),
                },
                s::Node::Encode {
                    io_id: 1,
                    preset: s::EncoderPreset::Auto {
                        quality_profile: s::QualityProfile::Medium,
                        quality_profile_dpr: None,
                        matte: None,
                        lossless: None,
                        allow: Some(s::AllowedFormats::modern_web_safe()),
                    },
                },
            ]),
        };
        let res2 =
            ctx2.build_inner(opaque_req).expect("Auto should fall back from denied JPEG to WebP");
        assert_eq!(res2.encodes[0].preferred_extension, "webp");
    }

    #[test]
    fn configure_security_keeps_valid_tightening_when_another_field_is_invalid() {
        // `configure_security` (infallible Rust helper) must still apply valid
        // tightening on `max_input_file_bytes` even if `max_threads: Some(0)` is invalid.
        let mut ctx = Context::create().unwrap();
        let mut bad = ExecutionSecurity::unspecified();
        bad.max_threads = Some(0);
        bad.max_input_file_bytes = Some(128);
        ctx.configure_security(bad.clone());
        assert_eq!(ctx.current_security().max_input_file_bytes, Some(128));
        assert_ne!(ctx.current_security().max_threads, Some(0));

        // `try_configure_security` fails loudly on the invalid field.
        let mut ctx2 = Context::create().unwrap();
        assert!(ctx2.try_configure_security(bad).is_err());
    }
}
