use crate::codecs::source_profile::SourceProfile;
use crate::codecs::tiny_lru::TinyLru;
use crate::errors::{ErrorCategory, ErrorKind, FlowError, Result};
use crate::graphics::bitmaps::BitmapWindowMut;
use imageflow_types::PixelLayout;
use lcms::api::{
    flags, CiexyY, CiexyYTriple, ColorSpace, Format, Intent, Plan, PlanOptions, Profile, ToneCurve,
    D65, REC709_PRIMARIES,
};
use std::sync::Arc;

/// `TYPE_CMYK_8_REV` (inverted CMYK: 255-C, 255-M, 255-Y, 255-K as produced by JPEG decoders).
const FORMAT_CMYK_8_REV: Format = Format::from_u32(401_441);

static PROFILE_TRANSFORMS: TinyLru<Arc<Plan>> = TinyLru::new(9);
static GRAY_TRANSFORMS: TinyLru<Arc<Plan>> = TinyLru::new(4);
static GAMA_TRANSFORMS: TinyLru<Arc<Plan>> = TinyLru::new(4);
static CICP_TRANSFORMS: TinyLru<Arc<Plan>> = TinyLru::new(4);

const HASH_SEED: u64 = 0x8ed1_2ad9_483d_28a0;

pub struct LcmsTransformCache;

impl LcmsTransformCache {
    /// Apply a color transform from `profile` to sRGB on the given BGRA frame.
    pub fn transform_to_srgb(
        frame: &mut BitmapWindowMut<u8>,
        profile: &SourceProfile,
    ) -> Result<()> {
        if profile.is_srgb() {
            return Ok(());
        }
        if frame.info().pixel_layout() != PixelLayout::BGRA {
            return Err(nerror!(
                ErrorKind::Category(ErrorCategory::InternalError),
                "Color profile application is only supported for Bgr32 and Bgra32 canvases"
            ));
        }

        match profile {
            SourceProfile::Srgb => Ok(()),
            SourceProfile::IccProfile(bytes) => {
                Self::transform_icc(frame, bytes, Format::BGRA_8, Format::BGRA_8, true)
            }
            SourceProfile::IccProfileGray(bytes) => Self::transform_icc_gray(frame, bytes),
            SourceProfile::CmykIcc(bytes) => {
                // CMYK input: byte 3 is K (black), not alpha. Set alpha to 255 on output.
                Self::transform_icc(frame, bytes, FORMAT_CMYK_8_REV, Format::BGRA_8, false)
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
            } => Self::transform_gama(
                frame, *gamma, *white_x, *white_y, *red_x, *red_y, *green_x, *green_y, *blue_x,
                *blue_y,
            ),
            SourceProfile::Cicp {
                color_primaries,
                transfer_characteristics,
                matrix_coefficients,
                full_range,
            } => Self::transform_cicp(
                frame,
                *color_primaries,
                *transfer_characteristics,
                *matrix_coefficients,
                *full_range,
            ),
        }
    }

    fn plan_options(copy_alpha: bool) -> PlanOptions {
        let mut f = flags::NO_CACHE;
        if copy_alpha {
            f |= flags::COPY_ALPHA;
        }
        PlanOptions::new().intent(Intent::Perceptual).flags(f)
    }

    fn transform_icc(
        frame: &mut BitmapWindowMut<u8>,
        icc_bytes: &[u8],
        input_format: Format,
        output_format: Format,
        preserve_alpha: bool,
    ) -> Result<()> {
        let hash = Self::hash_icc(icc_bytes, input_format, output_format);
        let plan = PROFILE_TRANSFORMS.try_get_or_create(hash, || {
            Self::create_icc_plan(icc_bytes, input_format, output_format, preserve_alpha)
                .map(Arc::new)
        })?;
        Self::apply_plan_bgra(frame, &plan, preserve_alpha)
    }

    fn create_icc_plan(
        icc_bytes: &[u8],
        input_format: Format,
        output_format: Format,
        preserve_alpha: bool,
    ) -> Result<Plan> {
        let src =
            Profile::open(icc_bytes).map_err(|e| FlowError::from_lcms_error(e).at(here!()))?;
        if input_format == Format::BGRA_8 && src.color_space() == ColorSpace::Cmyk {
            return Err(nerror!(
                ErrorKind::ColorProfileError,
                "ICC profile has CMYK color space but image data is RGB"
            ));
        }
        let dst = Profile::srgb();
        let opts = Self::plan_options(preserve_alpha);
        Plan::with_options(&src, &dst, input_format, output_format, &opts)
            .map_err(|e| FlowError::from_lcms_error(e).at(here!()))
    }

    fn transform_icc_gray(frame: &mut BitmapWindowMut<u8>, icc_bytes: &[u8]) -> Result<()> {
        let hash = Self::hash_icc(icc_bytes, Format::GRAY_8, Format::BGRA_8);
        let plan = GRAY_TRANSFORMS
            .try_get_or_create(hash, || Self::create_gray_plan(icc_bytes).map(Arc::new))?;
        Self::apply_gray_plan(frame, &plan)
    }

    fn create_gray_plan(icc_bytes: &[u8]) -> Result<Plan> {
        let src =
            Profile::open(icc_bytes).map_err(|e| FlowError::from_lcms_error(e).at(here!()))?;
        let dst = Profile::srgb();
        let opts = Self::plan_options(false);
        Plan::with_options(&src, &dst, Format::GRAY_8, Format::BGRA_8, &opts)
            .map_err(|e| FlowError::from_lcms_error(e).at(here!()))
    }

    fn apply_gray_plan(frame: &mut BitmapWindowMut<u8>, plan: &Plan) -> Result<()> {
        let w = frame.w() as usize;
        let mut gray_buf = vec![0u8; w];
        let mut alphas = vec![0u8; w];
        let mut scratch = plan.scratch();
        for mut scanline in frame.scanlines() {
            let row = scanline.row_mut();
            for ((px, g), a) in
                row.as_chunks::<4>().0.iter().zip(gray_buf.iter_mut()).zip(alphas.iter_mut())
            {
                *g = px[0];
                *a = px[3];
            }
            plan.apply(&mut scratch, &gray_buf, row);
            for (px, &a) in row.as_chunks_mut::<4>().0.iter_mut().zip(alphas.iter()) {
                px[3] = a;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn transform_gama(
        frame: &mut BitmapWindowMut<u8>,
        gamma: f64,
        white_x: f64,
        white_y: f64,
        red_x: f64,
        red_y: f64,
        green_x: f64,
        green_y: f64,
        blue_x: f64,
        blue_y: f64,
    ) -> Result<()> {
        let hash = Self::hash_gama(
            gamma, white_x, white_y, red_x, red_y, green_x, green_y, blue_x, blue_y,
        );
        let plan = GAMA_TRANSFORMS.try_get_or_create(hash, || {
            Self::create_gama_plan(
                gamma, white_x, white_y, red_x, red_y, green_x, green_y, blue_x, blue_y,
            )
            .map(Arc::new)
        })?;
        Self::apply_plan_bgra(frame, &plan, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn create_gama_plan(
        gamma: f64,
        white_x: f64,
        white_y: f64,
        red_x: f64,
        red_y: f64,
        green_x: f64,
        green_y: f64,
        blue_x: f64,
        blue_y: f64,
    ) -> Result<Plan> {
        let trc =
            ToneCurve::gamma(1.0 / gamma).map_err(|e| FlowError::from_lcms_error(e).at(here!()))?;
        let white_point = CiexyY { x: white_x, y: white_y, Y: 1.0 };
        let primaries = CiexyYTriple {
            Red: CiexyY { x: red_x, y: red_y, Y: 1.0 },
            Green: CiexyY { x: green_x, y: green_y, Y: 1.0 },
            Blue: CiexyY { x: blue_x, y: blue_y, Y: 1.0 },
        };
        let src = Profile::rgb(&white_point, &primaries, [&trc, &trc, &trc])
            .map_err(|e| FlowError::from_lcms_error(e).at(here!()))?;
        let dst = Profile::srgb();
        let opts = Self::plan_options(true);
        Plan::with_options(&src, &dst, Format::BGRA_8, Format::BGRA_8, &opts)
            .map_err(|e| FlowError::from_lcms_error(e).at(here!()))
    }

    fn transform_cicp(
        frame: &mut BitmapWindowMut<u8>,
        color_primaries: u8,
        transfer_characteristics: u8,
        matrix_coefficients: u8,
        full_range: bool,
    ) -> Result<()> {
        let hash = Self::hash_cicp(
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range,
        );
        let plan = CICP_TRANSFORMS.try_get_or_create(hash, || {
            Self::create_cicp_plan(color_primaries, transfer_characteristics).map(Arc::new)
        })?;
        Self::apply_plan_bgra(frame, &plan, true)
    }

    fn create_cicp_plan(color_primaries: u8, transfer_characteristics: u8) -> Result<Plan> {
        let (white_point, primaries) = cicp_primaries(color_primaries)?;
        let trc = cicp_transfer_curve(transfer_characteristics)?;
        let src = Profile::rgb(&white_point, &primaries, [&trc, &trc, &trc])
            .map_err(|e| FlowError::from_lcms_error(e).at(here!()))?;
        let dst = Profile::srgb();
        let opts = Self::plan_options(true);
        Plan::with_options(&src, &dst, Format::BGRA_8, Format::BGRA_8, &opts)
            .map_err(|e| FlowError::from_lcms_error(e).at(here!()))
    }

    fn apply_plan_bgra(
        frame: &mut BitmapWindowMut<u8>,
        plan: &Plan,
        preserve_alpha: bool,
    ) -> Result<()> {
        let mut scratch = plan.scratch();
        if preserve_alpha {
            // `flags::COPY_ALPHA` preserves the alpha channel in-place.
            for mut scanline in frame.scanlines() {
                plan.apply_in_place(&mut scratch, scanline.row_mut());
            }
        } else {
            // CMYK→BGRA: input byte 3 is K (black), not alpha. Force alpha to 255.
            for mut scanline in frame.scanlines() {
                let row = scanline.row_mut();
                plan.apply_in_place(&mut scratch, row);
                for px in row.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
        }
        Ok(())
    }

    // ---- Hashing helpers ----

    fn hash_icc(icc_bytes: &[u8], input_format: Format, output_format: Format) -> u64 {
        use std::hash::Hasher;
        let mut h = twox_hash::XxHash64::with_seed(HASH_SEED);
        h.write(icc_bytes);
        h.write_u32(input_format.code());
        h.write_u32(output_format.code());
        h.finish()
    }

    #[allow(clippy::too_many_arguments)]
    fn hash_gama(
        gamma: f64,
        white_x: f64,
        white_y: f64,
        red_x: f64,
        red_y: f64,
        green_x: f64,
        green_y: f64,
        blue_x: f64,
        blue_y: f64,
    ) -> u64 {
        use std::hash::Hasher;
        let mut h = twox_hash::XxHash64::with_seed(HASH_SEED);
        for v in [gamma, white_x, white_y, red_x, red_y, green_x, green_y, blue_x, blue_y] {
            h.write(&v.to_ne_bytes());
        }
        h.finish()
    }

    fn hash_cicp(cp: u8, tc: u8, mc: u8, fr: bool) -> u64 {
        use std::hash::Hasher;
        let mut h = twox_hash::XxHash64::with_seed(HASH_SEED);
        h.write_u8(cp);
        h.write_u8(tc);
        h.write_u8(mc);
        h.write_u8(fr as u8);
        h.finish()
    }
}

fn xy(x: f64, y: f64) -> CiexyY {
    CiexyY { x, y, Y: 1.0 }
}

/// ITU-T H.273 / CICP ColourPrimaries to (white point, RGB primaries).
fn cicp_primaries(code: u8) -> Result<(CiexyY, CiexyYTriple)> {
    const ILLUM_C: CiexyY = CiexyY { x: 0.310, y: 0.316, Y: 1.0 };
    const DCI_WHITE: CiexyY = CiexyY { x: 0.314, y: 0.351, Y: 1.0 };
    match code {
        // 1 = BT.709 / sRGB, 2 = Unspecified (assume sRGB)
        1 | 2 => Ok((D65, REC709_PRIMARIES)),
        // 4 = BT.470M
        4 => Ok((
            ILLUM_C,
            CiexyYTriple { Red: xy(0.67, 0.33), Green: xy(0.21, 0.71), Blue: xy(0.14, 0.08) },
        )),
        // 5 = BT.470BG
        5 => Ok((
            D65,
            CiexyYTriple { Red: xy(0.64, 0.33), Green: xy(0.29, 0.60), Blue: xy(0.15, 0.06) },
        )),
        // 6 = SMPTE 170M, 7 = SMPTE 240M
        6 | 7 => Ok((
            D65,
            CiexyYTriple { Red: xy(0.630, 0.340), Green: xy(0.310, 0.595), Blue: xy(0.155, 0.070) },
        )),
        // 8 = Generic film
        8 => Ok((
            ILLUM_C,
            CiexyYTriple { Red: xy(0.681, 0.319), Green: xy(0.243, 0.692), Blue: xy(0.145, 0.049) },
        )),
        // 9 = BT.2020 / BT.2100
        9 => Ok((
            D65,
            CiexyYTriple { Red: xy(0.708, 0.292), Green: xy(0.170, 0.797), Blue: xy(0.131, 0.046) },
        )),
        // 11 = SMPTE RP 431-2 (DCI-P3)
        11 => Ok((
            DCI_WHITE,
            CiexyYTriple { Red: xy(0.680, 0.320), Green: xy(0.265, 0.690), Blue: xy(0.150, 0.060) },
        )),
        // 12 = SMPTE EG 432-1 (Display P3)
        12 => Ok((
            D65,
            CiexyYTriple { Red: xy(0.680, 0.320), Green: xy(0.265, 0.690), Blue: xy(0.150, 0.060) },
        )),
        // 22 = EBU Tech 3213-E
        22 => Ok((
            D65,
            CiexyYTriple { Red: xy(0.630, 0.340), Green: xy(0.295, 0.605), Blue: xy(0.155, 0.077) },
        )),
        other => Err(nerror!(
            ErrorKind::ColorProfileError,
            "Unsupported CICP color primaries code: {}",
            other
        )),
    }
}

/// ITU-T H.273 / CICP TransferCharacteristics to decoding `ToneCurve` (EOTF).
fn cicp_transfer_curve(code: u8) -> Result<ToneCurve> {
    let curve = match code {
        // 1 = BT.709, 6 = SMPTE 170M, 14 = BT.2020 10-bit
        1 | 6 | 14 => {
            ToneCurve::parametric(4, &[1.0 / 0.45, 1.0 / 1.099, 0.099 / 1.099, 1.0 / 4.5, 0.081])
        }
        // 15 = BT.2020 12-bit
        15 => {
            const ALPHA: f64 = 1.099_296_826_809_44;
            const BETA: f64 = 0.018_053_968_510_807;
            ToneCurve::parametric(
                4,
                &[1.0 / 0.45, 1.0 / ALPHA, (ALPHA - 1.0) / ALPHA, 1.0 / 4.5, 4.5 * BETA],
            )
        }
        // 4 = BT.470M (gamma 2.2)
        4 => ToneCurve::gamma(2.2),
        // 5 = BT.470BG (gamma 2.8)
        5 => ToneCurve::gamma(2.8),
        // 7 = SMPTE 240M
        7 => ToneCurve::parametric(
            4,
            &[1.0 / 0.45, 1.0 / 1.1115, 0.1115 / 1.1115, 1.0 / 4.0, 0.0913],
        ),
        // 8 = Linear
        8 => Ok(ToneCurve::linear()),
        // 2 = Unspecified (assume sRGB), 13 = sRGB
        2 | 13 => Ok(ToneCurve::srgb()),
        // 16 = SMPTE ST 2084 (PQ)
        16 => {
            const N: usize = 4096;
            const M1: f64 = 2610.0 / 16384.0;
            const M2: f64 = 2523.0 / 4096.0 * 128.0;
            const C1: f64 = 3424.0 / 4096.0;
            const C2: f64 = 2413.0 / 4096.0 * 32.0;
            const C3: f64 = 2392.0 / 4096.0 * 32.0;
            let mut lut = Vec::with_capacity(N);
            for i in 0..N {
                let v = i as f64 / (N - 1) as f64;
                let p = v.powf(1.0 / M2);
                let num = (p - C1).max(0.0);
                let den = (C2 - C3 * p).max(1e-12);
                let lin = (num / den).powf(1.0 / M1);
                #[allow(clippy::manual_clamp)]
                lut.push(lin.max(0.0).min(1.0) as f32);
            }
            ToneCurve::tabulated_float(&lut)
        }
        // 18 = ARIB STD-B67 (HLG inverse OETF)
        18 => {
            const N: usize = 4096;
            const A: f64 = 0.178_832_77;
            const B: f64 = 1.0 - 4.0 * A;
            const C: f64 = 0.559_910_73;
            let mut lut = Vec::with_capacity(N);
            for i in 0..N {
                let v = i as f64 / (N - 1) as f64;
                let lin = if v <= 0.5 { (v * v) / 3.0 } else { (((v - C) / A).exp() + B) / 12.0 };
                #[allow(clippy::manual_clamp)]
                lut.push(lin.max(0.0).min(1.0) as f32);
            }
            ToneCurve::tabulated_float(&lut)
        }
        other => {
            return Err(nerror!(
                ErrorKind::ColorProfileError,
                "Unsupported CICP transfer characteristics code: {}",
                other
            ));
        }
    };
    curve.map_err(|e| FlowError::from_lcms_error(e).at(here!()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The x86 IIS worker-thread stack reservation (imageflow#737).
    const SMALL_HOST_STACK_BYTES: usize = 256 * 1024;

    /// The SWOP profile the JPEG decoder falls back to for CMYK images.
    static CMYK_ICC: &[u8] = include_bytes!("cmyk.icc");

    /// Building a CMYK LUT transform with pure-Rust `lcms` must fit easily on
    /// a 256 KB IIS worker thread stack (imageflow#737).
    #[test]
    fn cmyk_transform_builds_on_a_small_stack() {
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(SMALL_HOST_STACK_BYTES)
                .spawn_scoped(scope, || {
                    LcmsTransformCache::create_icc_plan(
                        CMYK_ICC,
                        FORMAT_CMYK_8_REV,
                        Format::BGRA_8,
                        false,
                    )
                    .map(|_| ())
                })
                .unwrap()
                .join()
                .unwrap()
        })
        .unwrap();
    }
}
