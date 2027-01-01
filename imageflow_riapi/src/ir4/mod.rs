use imageflow_helpers::preludes::from_std::*;
use imageflow_types as s;

mod encoder;
mod layout;
pub mod parsing;
mod schema;
mod srcset;

use crate::ir4::layout::*;
use crate::ir4::parsing::*;
use crate::sizing;
use crate::sizing::prelude::*;

pub use layout::ConstraintResults;

pub fn get_query_string_schema() -> Result<s::json_messages::QueryStringSchema, String> {
    schema::get_query_string_schema()
}

pub fn get_query_string_keys() -> Result<s::json_messages::QueryStringSchema, String> {
    schema::get_query_string_keys()
}

pub fn get_query_string_keys_by_backend() -> Vec<s::json_messages::RiapiKeysBackend> {
    schema::get_query_string_keys_by_backend()
}

pub fn validate_query_string(
    query_string: String,
) -> Result<s::json_messages::QueryStringValidationResults, String> {
    let url = format!("http://localhost/image.jpg?{}", query_string);
    let a = url::Url::from_str(&url).unwrap();
    let (_i, warns) = parse_url(&a);

    Ok(s::json_messages::QueryStringValidationResults {
        issues: warns.into_iter().map(|w| w.to_query_string_validation_issue()).collect(),
    })
}

pub fn process_constraint(
    source_w: i32,
    source_h: i32,
    constraint: &imageflow_types::Constraint,
) -> sizing::Result<ConstraintResults> {
    layout::Ir4Layout::process_constraint(source_w, source_h, constraint)
}

#[derive(Debug, Clone)]
pub enum Ir4Command {
    Instructions(Box<Instructions>),
    Url(String),
    QueryString(String),
}

impl Ir4Command {
    pub fn parse(&self) -> sizing::Result<Ir4Result> {
        let (i, warn) = match *self {
            Ir4Command::Url(ref url) => {
                let parsed = ::url::Url::from_str(url)
                    .map_err(|_| sizing::LayoutError::InvalidQueryString)?;
                parsing::parse_url(&parsed)
            }
            Ir4Command::Instructions(ref i) => ((**i).clone(), vec![]),
            Ir4Command::QueryString(ref s) => {
                let url = ::url::Url::from_str(&format!("https://fakeurl/img.jpg?{}", s))
                    .map_err(|_| sizing::LayoutError::InvalidQueryString)?;
                parsing::parse_url(&url)
            }
        };
        Ok(Ir4Result { parse_warnings: warn, parsed: i, steps: None, canvas: None })
    }
}

/// Minimal translation into framewise (delay as much as possible)
pub struct Ir4Translate {
    pub i: Ir4Command,
    pub decode_id: Option<i32>,
    pub encode_id: Option<i32>,
    pub watermarks: Option<Vec<imageflow_types::Watermark>>,
}

// If using trim.threshold, delayed expansion is required.

#[derive(Debug, Clone)]
pub struct Ir4Result {
    pub parse_warnings: Vec<parsing::ParseWarning>,
    pub parsed: Instructions,
    pub steps: Option<Vec<s::Node>>,
    pub canvas: Option<AspectRatio>,
}

impl Ir4Translate {
    pub fn get_decode_node_without_commands(&self) -> Option<s::Node> {
        let commands = self.i.parse().ok().and_then(|r| {
            let mut cmds = Vec::new();
            if r.parsed.autorotate == Some(false) {
                cmds.push(s::DecoderCommand::IgnoreExifOrientation);
            }
            if r.parsed.ignoreicc == Some(true) {
                cmds.push(s::DecoderCommand::DiscardColorProfile);
            }
            if r.parsed.ignore_icc_errors == Some(true) {
                cmds.push(s::DecoderCommand::IgnoreColorProfileErrors);
            }
            if let Some(frame) = r.parsed.frame {
                cmds.push(s::DecoderCommand::SelectFrame(frame));
            }
            if let Some(mode @ (s::JpegRestorationMode::Fast | s::JpegRestorationMode::Smart)) =
                r.parsed.jpeg_restore
            {
                cmds.push(s::DecoderCommand::RestoreJpeg(mode));
            }
            if cmds.is_empty() {
                None
            } else {
                Some(cmds)
            }
        });
        self.decode_id.map(|id| s::Node::Decode { io_id: id, commands })
    }

    pub fn translate(&self) -> sizing::Result<Ir4Result> {
        let mut r = self.i.parse()?;
        let mut b = crate::ir4::layout::FramewiseBuilder::new();

        let target_w = r.parsed.w.or(r.parsed.legacy_max_width).filter(|&v| v > 0);
        let target_h = r.parsed.h.or(r.parsed.legacy_max_height).filter(|&v| v > 0);
        let has_smart_crop_request =
            r.parsed.c_focus.is_some() || r.parsed.c_salient_areas.is_some();
        let smart_crop_aspect = match (has_smart_crop_request, target_w, target_h) {
            (true, Some(w), Some(h)) => Some((w as u32, h as u32)),
            _ => None,
        };

        // Expand decoder early if trimming whitespace or running content-aware smart crop.
        let needs_early_decode =
            r.parsed.trim_whitespace_threshold.is_some() || smart_crop_aspect.is_some();
        let delayed_id = if needs_early_decode {
            if let Some(n) = self.get_decode_node_without_commands() {
                b.add(n);
            }
            None
        } else {
            self.decode_id
        };
        // Add CropWhitespace
        if let Some(threshold) = r.parsed.trim_whitespace_threshold {
            b.add(s::Node::CropWhitespace {
                threshold: cmp::max(0, threshold) as u32,
                percent_padding: r.parsed.trim_whitespace_padding_percent.unwrap_or(0f32),
            });
        }
        // Add SmartCrop
        if let Some((aspect_w, aspect_h)) = smart_crop_aspect {
            let mut manual_focus = Vec::new();
            let focus = match &r.parsed.c_focus {
                Some(SmartCropFocusInstruction::Auto) => s::SmartCropFocus::Auto,
                Some(SmartCropFocusInstruction::Faces) => s::SmartCropFocus::Faces,
                Some(SmartCropFocusInstruction::Saliency) => s::SmartCropFocus::Saliency,
                Some(SmartCropFocusInstruction::Rects(rects)) => {
                    for &[x1, y1, x2, y2] in rects {
                        manual_focus.push(s::FocusRegion {
                            x1: x1 as f32,
                            y1: y1 as f32,
                            x2: x2 as f32,
                            y2: y2 as f32,
                            weight: None,
                        });
                    }
                    s::SmartCropFocus::ManualOnly
                }
                None => s::SmartCropFocus::ManualOnly,
            };
            if let Some(areas) = &r.parsed.c_salient_areas {
                for &[x1, y1, x2, y2, weight] in areas {
                    manual_focus.push(s::FocusRegion {
                        x1: x1 as f32,
                        y1: y1 as f32,
                        x2: x2 as f32,
                        y2: y2 as f32,
                        weight: Some(weight as f32),
                    });
                }
            }
            let mode = if r.parsed.c_zoom == Some(true) {
                s::SmartCropMode::Maximal
            } else {
                s::SmartCropMode::Minimal
            };
            b.add(s::Node::SmartCrop { aspect_w, aspect_h, focus, mode, manual_focus });
        }

        // Strip early-expanded instructions from the remaining CommandString.
        let mut remaining: Instructions = r.parsed.clone();
        remaining.trim_whitespace_padding_percent = None;
        remaining.trim_whitespace_threshold = None;
        if smart_crop_aspect.is_some() {
            let final_mode = remaining.c_final_mode;
            remaining.c_focus = None;
            remaining.c_salient_areas = None;
            remaining.c_zoom = None;
            remaining.c_final_mode = None;
            if let Some(fm) = final_mode {
                remaining.mode = Some(fm);
            } else if remaining.mode.is_none() {
                remaining.mode = Some(FitMode::Crop);
            }
        } else {
            // Strip unused smart-crop keys (e.g. without both w and h) so Ir4Expand doesn't fail.
            remaining.c_focus = None;
            remaining.c_salient_areas = None;
            remaining.c_zoom = None;
            remaining.c_final_mode = None;
        }

        b.add(s::Node::CommandString {
            kind: s::CommandStringKind::ImageResizer4,
            value: remaining.to_string(),
            decode: delayed_id,
            encode: self.encode_id,
            watermarks: self.watermarks.clone(),
        });

        r.steps = Some(b.into_steps());
        Ok(r)
    }
}

#[derive(Debug, Clone)]
pub struct Ir4SourceFrameInfo {
    pub w: i32,
    pub h: i32,
    pub fmt: s::PixelFormat,
    pub original_mime: Option<String>,
    pub lossless: bool,
}

/// Cannot expand decoder. use `Ir4Translate` for that.
#[derive(Debug, Clone)]
pub struct Ir4Expand {
    pub i: Ir4Command,
    pub source: Ir4SourceFrameInfo,
    /// The actual, not-pre-shrunk image width. May differ from the bitmap size during IDCT scaling
    pub reference_width: i32,
    /// The actual, not-pre-shrunk image height. May differ from the bitmap size during IDCT scaling
    pub reference_height: i32,
    pub encode_id: Option<i32>,
    pub watermarks: Option<Vec<imageflow_types::Watermark>>,
}

impl Ir4Expand {
    pub fn get_preshrink_ratio(&self) -> sizing::Result<f64> {
        let i = self.i.parse()?.parsed;

        let layout = self.get_layout(&i)?;
        let (from, to): (AspectRatio, AspectRatio) = layout.get_downscaling()?;

        let downscale_ratio =
            (f64::from(from.w) / f64::from(to.w)).min(f64::from(from.h) / f64::from(to.w));

        Ok(i.min_precise_scaling_ratio.unwrap_or(2.1f32) as f64 / downscale_ratio)
    }

    pub fn get_decode_commands(&self) -> sizing::Result<Option<Vec<s::DecoderCommand>>> {
        //TODO: consider smallvec or generalizing decoder hints
        let i = self.i.parse()?.parsed;

        // Default to gamma correct
        let gamma_correct = i.down_colorspace != Some(ScalingColorspace::Srgb);

        let preshrink_ratio = self.get_preshrink_ratio()?;

        let scaled_width = (f64::from(self.source.w) * preshrink_ratio).floor() as i64;
        let scaled_height = (f64::from(self.source.h) * preshrink_ratio).floor() as i64;
        let mut vec = Vec::with_capacity(4);

        if i.ignoreicc == Some(true) {
            vec.push(s::DecoderCommand::DiscardColorProfile);
        }
        if i.ignore_icc_errors == Some(true) {
            vec.push(s::DecoderCommand::IgnoreColorProfileErrors);
        }
        if i.autorotate == Some(false) {
            vec.push(s::DecoderCommand::IgnoreExifOrientation);
        }

        if preshrink_ratio < 1f64 {
            vec.push(s::DecoderCommand::JpegDownscaleHints(s::JpegIDCTDownscaleHints {
                scale_luma_spatially: Some(gamma_correct),
                gamma_correct_for_srgb_during_spatial_luma_scaling: Some(gamma_correct),
                width: scaled_width,
                height: scaled_height,
            }));
            if !gamma_correct {
                vec.push(s::DecoderCommand::WebPDecoderHints(s::WebPDecoderHints {
                    width: scaled_width as i32,
                    height: scaled_height as i32,
                }));
            }
        }
        if let Some(frame) = i.frame {
            vec.push(s::DecoderCommand::SelectFrame(frame));
        }
        if let Some(mode @ (s::JpegRestorationMode::Fast | s::JpegRestorationMode::Smart)) =
            i.jpeg_restore
        {
            vec.push(s::DecoderCommand::RestoreJpeg(mode));
        }

        if vec.is_empty() {
            Ok(None)
        } else {
            Ok(Some(vec))
        }
    }

    pub fn get_canvas_size(&self) -> sizing::Result<AspectRatio> {
        let i = self.i.parse()?.parsed;
        let (_, layout) = self.get_layout(&i).unwrap().get_crop_and_layout().unwrap();
        Ok(layout.get_box(BoxTarget::CurrentCanvas))
    }

    pub fn get_layout(&self, i: &Instructions) -> sizing::Result<Ir4Layout> {
        if i.trim_whitespace_threshold.is_some()
            || i.c_focus.is_some()
            || i.c_salient_areas.is_some()
        {
            return Err(sizing::LayoutError::ContentDependent);
        }
        Ok(layout::Ir4Layout::new(
            i.clone(),
            self.source.w,
            self.source.h,
            self.reference_width,
            self.reference_height,
        ))
    }

    pub fn expand_steps(&self) -> sizing::Result<Ir4Result> {
        let mut r = self.i.parse()?;

        let layout = self.get_layout(&r.parsed)?;

        let mut b = FramewiseBuilder::new();
        r.canvas = Some(layout.add_steps(&mut b, &self.watermarks)?.canvas);

        if let Some(n) = self.get_encoder_node(&r.parsed) {
            b.add(n);
        }
        r.steps = Some(b.into_steps());
        Ok(r)
    }

    pub fn get_encoder_node(&self, i: &Instructions) -> Option<s::Node> {
        if let Some(id) = self.encode_id {
            let preset = crate::ir4::encoder::calculate_encoder_preset(i);
            Some(s::Node::Encode { io_id: id, preset })
        } else {
            None
        }
    }
}
