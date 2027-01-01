use super::internal_prelude::*;

pub static CAPTURE_BITMAP_KEY: CaptureBitmapKeyDef = CaptureBitmapKeyDef {};
pub static DECODER: DecoderDef = DecoderDef {};
pub static ENCODE: EncoderDef = EncoderDef {};
pub static PRIMITIVE_DECODER: DecoderPrimitiveDef = DecoderPrimitiveDef {};

#[derive(Debug, Clone)]
pub struct CaptureBitmapKeyDef {}

impl CaptureBitmapKeyDef {
    fn get_capture_id(&self, p: &NodeParams) -> Result<i32> {
        if let NodeParams::Json(s::Node::CaptureBitmapKey { capture_id }) = *p {
            Ok(capture_id)
        } else {
            Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need CaptureBitmapKey, got {:?}", p))
        }
    }
}

impl NodeDef for CaptureBitmapKeyDef {
    fn fqn(&self) -> &'static str {
        "imazen.capture_bitmap_key"
    }
    fn edges_required(&self, _p: &NodeParams) -> Result<(EdgesIn, EdgesOut)> {
        Ok((EdgesIn::OneInput, EdgesOut::Any))
    }

    fn validate_params(&self, p: &NodeParams) -> Result<()> {
        self.get_capture_id(p).map(|_| ())
    }

    fn estimate(&self, ctx: &mut OpCtxMut, ix: NodeIndex) -> Result<FrameEstimate> {
        ctx.frame_est_from(ix, EdgeKind::Input).map_err(|e| e.at(here!()))
    }

    fn can_execute(&self) -> bool {
        true
    }

    fn execute(&self, ctx: &mut OpCtxMut, ix: NodeIndex) -> Result<NodeResult> {
        let capture_id = self.get_capture_id(&ctx.weight(ix).params)?;
        let bitmap_key = ctx.bitmap_key_from(ix, EdgeKind::Input).map_err(|e| e.at(here!()))?;
        ctx.c.insert_captured_bitmap_key(capture_id, bitmap_key);
        Ok(NodeResult::Frame(bitmap_key))
    }
}

#[derive(Debug, Clone)]
pub struct DecoderDef {}

fn decoder_get_io_id(params: &NodeParams) -> Result<i32> {
    if let NodeParams::Json(s::Node::Decode { io_id, .. }) = *params {
        Ok(io_id)
    } else {
        Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need Decode, got {:?}", params))
    }
}
fn decoder_estimate(ctx: &mut OpCtxMut, ix: NodeIndex) -> Result<FrameEstimate> {
    let io_id = decoder_get_io_id(&ctx.weight(ix).params).map_err(|e| e.at(here!()))?;
    let frame_info = ctx.c.get_scaled_unrotated_image_info(io_id).map_err(|e| e.at(here!()))?;

    Ok(FrameEstimate::Some(FrameInfo {
        fmt: frame_info.frame_decodes_into,
        w: frame_info.image_width,
        h: frame_info.image_height,
    }))
}

impl NodeDef for DecoderDef {
    fn fqn(&self) -> &'static str {
        "imazen.decoder"
    }
    fn edges_required(&self, p: &NodeParams) -> Result<(EdgesIn, EdgesOut)> {
        Ok((EdgesIn::NoInput, EdgesOut::Any))
    }

    fn validate_params(&self, p: &NodeParams) -> Result<()> {
        decoder_get_io_id(p).map_err(|e| e.at(here!())).map(|_| ())
    }

    fn tell_decoder(&self, p: &NodeParams) -> Result<Option<(i32, Vec<s::DecoderCommand>)>> {
        if let NodeParams::Json(s::Node::Decode { io_id, ref commands }) = *p {
            Ok(commands.as_ref().map(|v| (io_id, v.clone())))
        } else {
            Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need Decode, got {:?}", p))
        }
    }

    fn estimate(&self, ctx: &mut OpCtxMut, ix: NodeIndex) -> Result<FrameEstimate> {
        decoder_estimate(ctx, ix).map_err(|e| e.at(here!()))
    }
    fn can_expand(&self) -> bool {
        true
    }

    fn expand(&self, ctx: &mut OpCtxMut, ix: NodeIndex) -> Result<()> {
        let (io_id, ignore_orientation) = match ctx.weight(ix).params {
            NodeParams::Json(s::Node::Decode { io_id, ref commands }) => (
                io_id,
                commands
                    .as_ref()
                    .is_some_and(|cmds| cmds.contains(&s::DecoderCommand::IgnoreExifOrientation)),
            ),
            ref other => {
                return Err(nerror!(
                    crate::ErrorKind::NodeParamsMismatch,
                    "Need Decode, got {:?}",
                    other
                ));
            }
        };

        if ignore_orientation {
            ctx.c
                .tell_decoder(io_id, s::DecoderCommand::IgnoreExifOrientation)
                .map_err(|e| e.at(here!()))?;
        }

        // Add the necessary rotation step afterwards
        if !ignore_orientation
            && let Some(exif_flag) =
                ctx.c.get_exif_rotation_flag(io_id).map_err(|e| e.at(here!()))?
            && exif_flag > 0
        {
            let new_node = ctx.graph.add_node(Node::n(
                &APPLY_ORIENTATION,
                NodeParams::Json(s::Node::ApplyOrientation { flag: exif_flag }),
            ));
            ctx.copy_edges_to(ix, new_node, EdgeDirection::Outgoing);
            ctx.delete_child_edges_for(ix);
            ctx.graph.add_edge(ix, new_node, EdgeKind::Input).unwrap();
        }
        // Mutate instead of replace
        ctx.weight_mut(ix).def = &PRIMITIVE_DECODER;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct DecoderPrimitiveDef {}

impl DecoderPrimitiveDef {
    fn get(&self, params: &NodeParams) -> Result<(i32, Option<Vec<s::DecoderCommand>>)> {
        if let NodeParams::Json(s::Node::Decode { io_id, ref commands }) = *params {
            Ok((io_id, commands.clone()))
        } else {
            Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need Decode, got {:?}", params))
        }
    }
}

impl NodeDef for DecoderPrimitiveDef {
    fn fqn(&self) -> &'static str {
        "imazen.primitive_decoder"
    }
    fn edges_required(&self, p: &NodeParams) -> Result<(EdgesIn, EdgesOut)> {
        Ok((EdgesIn::NoInput, EdgesOut::Any))
    }

    fn validate_params(&self, p: &NodeParams) -> Result<()> {
        // TODO: validate DecoderCommands?
        decoder_get_io_id(p).map_err(|e| e.at(here!())).map(|_| ())
    }

    fn tell_decoder(&self, p: &NodeParams) -> Result<Option<(i32, Vec<s::DecoderCommand>)>> {
        let (io_id, commands) = self.get(p)?;
        if let Some(v) = commands {
            Ok(Some((io_id, v)))
        } else {
            Ok(None)
        }
    }

    fn estimate(&self, ctx: &mut OpCtxMut, ix: NodeIndex) -> Result<FrameEstimate> {
        decoder_estimate(ctx, ix).map_err(|e| e.at(here!()))
    }
    fn can_execute(&self) -> bool {
        true
    }

    fn execute(&self, ctx: &mut OpCtxMut, ix: NodeIndex) -> Result<NodeResult> {
        let io_id = decoder_get_io_id(&ctx.weight(ix).params)?;

        let estimate = self.estimate(ctx, ix)?;

        validate_frame_size(
            estimate,
            &ctx.c.current_security().max_decode_size,
            "max_decode_size",
        )?;

        if let Some(max_total) = ctx.c.current_security().max_total_file_pixels
            && let FrameEstimate::Some(info) | FrameEstimate::UpperBound(info) = estimate
        {
            let frame_pixels =
                u64::from(info.w.max(0) as u32).saturating_mul(u64::from(info.h.max(0) as u32));
            if frame_pixels > max_total {
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "Frame pixel count {} exceeds max_total_file_pixels {}",
                    frame_pixels,
                    max_total
                ));
            }
        }

        let mut codec = ctx.c.get_codec(io_id).map_err(|e| e.at(here!()))?;
        let decoder = codec.ensure_decoder(ctx.c).map_err(|e| e.at(here!()))?;

        let result = decoder.read_frame(ctx.c).map_err(|e| e.at(here!()))?;

        if decoder.has_more_frames()? {
            ctx.set_more_frames(true);
        }

        Ok(NodeResult::Frame(result))
    }
}

fn validate_frame_size(
    est: FrameEstimate,
    limit_maybe: &Option<imageflow_types::FrameSizeLimit>,
    limit_name: &'static str,
) -> Result<()> {
    if let Some(limit) = limit_maybe {
        // Validate frame size
        let info = match est {
            FrameEstimate::Some(info) => Some(info),
            FrameEstimate::UpperBound(info) => Some(info),
            _ => None,
        };
        if let Some(frame_info) = info {
            if limit.w.leading_zeros() == 0 || limit.h.leading_zeros() == 0 {
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "{} values overflow an i32",
                    limit_name
                ));
            }
            if frame_info.w > limit.w as i32 {
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "Frame width {} exceeds {}.w {}",
                    frame_info.w,
                    limit_name,
                    limit.w
                ));
            }
            if frame_info.h > limit.h as i32 {
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "Frame height {} exceeds {}.h {}",
                    frame_info.h,
                    limit_name,
                    limit.h
                ));
            }
            let megapixels = frame_info.w as f32 * frame_info.h as f32 / 1000000f32;
            if megapixels > limit.megapixels {
                return Err(nerror!(
                    ErrorKind::SizeLimitExceeded,
                    "Frame megapixels {} exceeds {}.megapixels {}",
                    megapixels,
                    limit_name,
                    limit.megapixels
                ));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct EncoderDef {}

impl EncoderDef {
    fn get(&self, params: &NodeParams) -> Result<(i32, s::EncoderPreset)> {
        if let NodeParams::Json(s::Node::Encode { io_id, ref preset }) = *params {
            Ok((io_id, preset.clone()))
        } else {
            Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need Encode, got {:?}", params))
        }
    }
}

impl NodeDef for EncoderDef {
    fn fqn(&self) -> &'static str {
        "imazen.primitive_encoder"
    }
    fn edges_required(&self, p: &NodeParams) -> Result<(EdgesIn, EdgesOut)> {
        Ok((EdgesIn::OneInput, EdgesOut::None))
    }

    fn validate_params(&self, p: &NodeParams) -> Result<()> {
        // TODO: validate Presets?
        self.get(p).map_err(|e| e.at(here!())).map(|_| ())
    }

    fn estimate(&self, ctx: &mut OpCtxMut, ix: NodeIndex) -> Result<FrameEstimate> {
        ctx.frame_est_from(ix, EdgeKind::Input).map_err(|e| e.at(here!()))
    }
    fn can_execute(&self) -> bool {
        true
    }

    fn execute(&self, ctx: &mut OpCtxMut, ix: NodeIndex) -> Result<NodeResult> {
        let (io_id, preset) = self.get(&ctx.weight(ix).params)?;

        let input_key = ctx.bitmap_key_from(ix, EdgeKind::Input).map_err(|e| e.at(here!()))?;

        // Validate max encode size
        let estimate = self.estimate(ctx, ix)?;
        validate_frame_size(
            estimate,
            &ctx.c.current_security().max_encode_size,
            "max_encode_size",
        )?;

        let decoders = ctx
            .get_decoder_io_ids_and_indexes(ix)
            .into_iter()
            .map(|(io_id, ix)| io_id)
            .collect::<Vec<i32>>();

        let mut codec = ctx.c.get_codec(io_id).map_err(|e| e.at(here!()))?;
        let result =
            codec.write_frame(ctx.c, &preset, input_key, &decoders).map_err(|e| e.at(here!()))?;

        Ok(NodeResult::Encoded(result))
    }
}
