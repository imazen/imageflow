//! Content-aware smart cropping node (`imazen.smart_crop`), powered by pure
//! safe-Rust `zensally` + `zensally-micro` (`#![forbid(unsafe_code)]`, zero
//! `tract` / ONNX Runtime / C++ dependencies).

use super::internal_prelude::*;
#[cfg(feature = "smart-crop")]
use std::sync::{Mutex, PoisonError};

pub static SMART_CROP: SmartCropDef = SmartCropDef;

#[derive(Debug, Clone)]
pub struct SmartCropDef;

impl NodeDef for SmartCropDef {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}

#[cfg(feature = "smart-crop")]
static AUTO_ANALYZER: Mutex<Option<zensally_micro::CropAnalyzerV2>> = Mutex::new(None);
#[cfg(feature = "smart-crop")]
static SALIENCY_ANALYZER: Mutex<Option<zensally_micro::MicroCropAnalyzer>> = Mutex::new(None);
#[cfg(feature = "smart-crop")]
static FACE_DETECTOR: Mutex<Option<zensally_micro::YuNetMicroDetector>> = Mutex::new(None);

#[cfg(feature = "smart-crop")]
fn map_micro_error(context: &str, err: whereat::At<zensally_micro::MicroError>) -> FlowError {
    match err.error() {
        zensally_micro::MicroError::Cancelled(zc::how_far::StopReason::TimedOut) => {
            nerror!(ErrorKind::OperationTimedOut, "{}: {}", context, err)
        }
        zensally_micro::MicroError::Cancelled(_) => {
            nerror!(ErrorKind::OperationCancelled, "{}: {}", context, err)
        }
        _ => nerror!(ErrorKind::InternalError, "{}: {}", context, err),
    }
}

/// Centered aspect-ratio fallback when the solver returns `None` (e.g. tiny or
/// zero-energy inputs).
#[cfg(feature = "smart-crop")]
fn centered_aspect_crop(
    src_w: u32,
    src_h: u32,
    aspect_w: u32,
    aspect_h: u32,
) -> (u32, u32, u32, u32) {
    let target_ratio = f64::from(aspect_w) / f64::from(aspect_h);
    let src_ratio = f64::from(src_w) / f64::from(src_h);
    let (cw, ch) = if src_ratio > target_ratio {
        let ch = src_h;
        let cw = ((f64::from(ch) * target_ratio).round() as u32).clamp(1, src_w);
        (cw, ch)
    } else {
        let cw = src_w;
        let ch = ((f64::from(cw) / target_ratio).round() as u32).clamp(1, src_h);
        (cw, ch)
    };
    let x1 = (src_w - cw) / 2;
    let y1 = (src_h - ch) / 2;
    (x1, y1, x1 + cw, y1 + ch)
}

#[cfg(feature = "smart-crop")]
fn clamp_crop_rect(
    rect: Option<zensally::CropRect>,
    src_w: u32,
    src_h: u32,
    aspect_w: u32,
    aspect_h: u32,
) -> (u32, u32, u32, u32) {
    if let Some(r) = rect {
        let x1 = r.x.min(src_w.saturating_sub(1));
        let y1 = r.y.min(src_h.saturating_sub(1));
        let x2 = x1.saturating_add(r.w.max(1)).min(src_w);
        let y2 = y1.saturating_add(r.h.max(1)).min(src_h);
        if x2 > x1 && y2 > y1 {
            return (x1, y1, x2, y2);
        }
    }
    centered_aspect_crop(src_w, src_h, aspect_w, aspect_h)
}

#[cfg(feature = "smart-crop")]
fn run_smart_crop(
    bitmap: &crate::graphics::bitmaps::Bitmap,
    aspect_w: u32,
    aspect_h: u32,
    focus: s::SmartCropFocus,
    mode: s::SmartCropMode,
    manual_focus: &[s::FocusRegion],
    stop: &dyn enough::Stop,
) -> Result<(u32, u32, u32, u32)> {
    use enough::Stop;
    use zc::how_far::StopOnly;
    use zensally::sat_crop::{
        solve_crop_sat, CropInputSources, DualIntegralMap, SatCropConfig, SatCropMode, TargetToSrc,
    };

    let (pixels, stride) = bitmap.as_strided();
    let img_ref = zensally::ImageRef::new_strided(
        pixels,
        bitmap.w(),
        bitmap.h(),
        stride,
        zensally::PixelFormat::Rgba,
    )
    .map_err(|e| nerror!(ErrorKind::InvalidState, "smart_crop ImageRef error: {}", e))?;

    let pulse = StopOnly::borrowed(stop);
    if let Err(reason) = pulse.check() {
        return Err(match reason {
            zc::how_far::StopReason::TimedOut => {
                nerror!(ErrorKind::OperationTimedOut, "smart_crop timed out")
            }
            _ => nerror!(ErrorKind::OperationCancelled, "smart_crop cancelled"),
        });
    }

    let regions: Vec<zensally::FocusRegion> = manual_focus
        .iter()
        .filter(|r| r.weight.unwrap_or(1.0) > 0.0)
        .map(|r| zensally::FocusRegion { x1: r.x1, y1: r.y1, x2: r.x2, y2: r.y2 })
        .collect();

    let sat_mode = match mode {
        s::SmartCropMode::Minimal => SatCropMode::Minimal,
        s::SmartCropMode::Maximal => SatCropMode::Maximal,
        other => {
            return Err(nerror!(
                ErrorKind::InvalidNodeParams,
                "Unsupported SmartCropMode: {:?}",
                other
            ));
        }
    };

    let rect = match focus {
        s::SmartCropFocus::ManualOnly => {
            let to_src = TargetToSrc::stretch(bitmap.w(), bitmap.h(), 512, 384);
            let sources = CropInputSources { manual_focus: &regions, ..Default::default() };
            let map = DualIntegralMap::from_crop_inputs(&sources, 64, 48, &to_src, 0.25);
            solve_crop_sat(&map, &to_src, (aspect_w, aspect_h), sat_mode, &SatCropConfig::default())
        }
        s::SmartCropFocus::Saliency => {
            let mut guard = SALIENCY_ANALYZER.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.is_none() {
                *guard = Some(
                    zensally_micro::MicroCropAnalyzer::new()
                        .map_err(|e| map_micro_error("load MicroCropAnalyzer", e))?,
                );
            }
            let analyzer = guard.as_mut().unwrap();
            let (map, to_src) = analyzer
                .build_integral_map_with_pulse(&img_ref, &[], &regions, &pulse)
                .map_err(|e| map_micro_error("saliency smart_crop", e))?;
            solve_crop_sat(&map, &to_src, (aspect_w, aspect_h), sat_mode, &SatCropConfig::default())
        }
        s::SmartCropFocus::Auto => {
            let mut guard = AUTO_ANALYZER.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.is_none() {
                *guard = Some(
                    zensally_micro::CropAnalyzerV2::new()
                        .map_err(|e| map_micro_error("load CropAnalyzerV2", e))?,
                );
            }
            let analyzer = guard.as_mut().unwrap();
            analyzer
                .compute_crop_with_pulse(&img_ref, (aspect_w, aspect_h), sat_mode, &regions, &pulse)
                .map_err(|e| map_micro_error("auto smart_crop", e))?
        }
        s::SmartCropFocus::Faces => {
            let faces = {
                let mut guard = FACE_DETECTOR.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.is_none() {
                    *guard = Some(
                        zensally_micro::YuNetMicroDetector::new()
                            .map_err(|e| map_micro_error("load YuNetMicroDetector", e))?,
                    );
                }
                if let Err(reason) = pulse.check() {
                    return Err(match reason {
                        zc::how_far::StopReason::TimedOut => {
                            nerror!(ErrorKind::OperationTimedOut, "smart_crop timed out")
                        }
                        _ => nerror!(ErrorKind::OperationCancelled, "smart_crop cancelled"),
                    });
                }
                guard.as_mut().unwrap().detect_with_landmarks(&img_ref)
            };

            if !faces.is_empty() || !regions.is_empty() {
                let to_src = TargetToSrc::stretch(bitmap.w(), bitmap.h(), 512, 384);
                let sources = CropInputSources {
                    faces: &faces,
                    manual_focus: &regions,
                    ..Default::default()
                };
                let map = DualIntegralMap::from_crop_inputs(&sources, 64, 48, &to_src, 0.25);
                solve_crop_sat(
                    &map,
                    &to_src,
                    (aspect_w, aspect_h),
                    sat_mode,
                    &SatCropConfig::default(),
                )
            } else {
                // No faces detected — fall back cleanly to general saliency + person analysis.
                let mut guard = AUTO_ANALYZER.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.is_none() {
                    *guard = Some(
                        zensally_micro::CropAnalyzerV2::new()
                            .map_err(|e| map_micro_error("load CropAnalyzerV2", e))?,
                    );
                }
                guard
                    .as_mut()
                    .unwrap()
                    .compute_crop_with_pulse(
                        &img_ref,
                        (aspect_w, aspect_h),
                        sat_mode,
                        &regions,
                        &pulse,
                    )
                    .map_err(|e| map_micro_error("faces fallback smart_crop", e))?
            }
        }
        other => {
            return Err(nerror!(
                ErrorKind::InvalidNodeParams,
                "Unsupported SmartCropFocus: {:?}",
                other
            ));
        }
    };

    Ok(clamp_crop_rect(rect, bitmap.w(), bitmap.h(), aspect_w, aspect_h))
}

impl NodeDefOneInputExpand for SmartCropDef {
    fn fqn(&self) -> &'static str {
        "imazen.smart_crop"
    }

    fn validate_params(&self, p: &NodeParams) -> Result<()> {
        if let NodeParams::Json(s::Node::SmartCrop {
            aspect_w, aspect_h, ref manual_focus, ..
        }) = *p
        {
            if aspect_w == 0 || aspect_h == 0 {
                return Err(nerror!(
                    ErrorKind::InvalidNodeParams,
                    "SmartCrop requires non-zero aspect_w and aspect_h, got {}x{}",
                    aspect_w,
                    aspect_h
                ));
            }
            for r in manual_focus {
                if !r.x1.is_finite()
                    || !r.y1.is_finite()
                    || !r.x2.is_finite()
                    || !r.y2.is_finite()
                    || r.x2 <= r.x1
                    || r.y2 <= r.y1
                {
                    return Err(nerror!(
                        ErrorKind::InvalidNodeParams,
                        "SmartCrop manual_focus region must have finite coordinates with x2 > x1 and y2 > y1, got {:?}",
                        r
                    ));
                }
                if let Some(w) = r.weight
                    && (!w.is_finite() || w < 0.0)
                {
                    return Err(nerror!(
                        ErrorKind::InvalidNodeParams,
                        "SmartCrop manual_focus weight must be finite and non-negative, got {}",
                        w
                    ));
                }
            }
            Ok(())
        } else {
            Err(nerror!(ErrorKind::NodeParamsMismatch, "Need SmartCrop, got {:?}", p))
        }
    }

    fn estimate(&self, _p: &NodeParams, _input: FrameEstimate) -> Result<FrameEstimate> {
        Ok(FrameEstimate::Impossible)
    }

    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        p: NodeParams,
        _parent: FrameInfo,
    ) -> Result<()> {
        NodeDefOneInputExpand::validate_params(self, &p)?;
        if ctx.c.current_security().allow_smart_crop == Some(false) {
            return Err(nerror!(
                ErrorKind::InvalidOperation,
                "Smart crop is disabled by ExecutionSecurity.allow_smart_crop"
            )
            .with_reason("smart_crop_denied"));
        }

        let NodeParams::Json(s::Node::SmartCrop { aspect_w, aspect_h, focus, mode, manual_focus }) =
            p
        else {
            return Err(nerror!(ErrorKind::NodeParamsMismatch, "Need SmartCrop, got {:?}", p));
        };

        #[cfg(not(feature = "smart-crop"))]
        {
            let _ = (ctx, ix, aspect_w, aspect_h, focus, mode, manual_focus);
            return Err(nerror!(
                ErrorKind::CodecDisabledError,
                "Smart cropping requires the 'smart-crop' feature"
            )
            .with_reason("feature_disabled"));
        }

        #[cfg(feature = "smart-crop")]
        {
            let (x1, y1, x2, y2) = match ctx.first_parent_input_weight(ix).unwrap().result {
                NodeResult::Frame(bitmap_key) => {
                    let bitmaps = ctx.c.borrow_bitmaps().map_err(|e| e.track())?;
                    let bitmap = bitmaps.try_borrow(bitmap_key).map_err(|e| e.track())?;
                    let stop = ctx.c.cancellation_token();
                    run_smart_crop(&bitmap, aspect_w, aspect_h, focus, mode, &manual_focus, &stop)?
                }
                other => {
                    return Err(nerror!(
                        ErrorKind::InvalidOperation,
                        "Cannot SmartCrop without a parent bitmap; got {:?}",
                        other
                    ));
                }
            };

            ctx.replace_node(
                ix,
                vec![Node::n(&CROP, NodeParams::Json(s::Node::Crop { x1, y1, x2, y2 }))],
            );
            Ok(())
        }
    }
}
