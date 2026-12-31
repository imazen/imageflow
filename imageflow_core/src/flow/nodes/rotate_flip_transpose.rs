use super::internal_prelude::*;
use zenpixels::Orientation;
use zenpixels_convert::{ConvertError, StopOnly, StopReason};

pub static FLIP_V_PRIMITIVE: FlipVerticalMutNodeDef = FlipVerticalMutNodeDef {};
pub static FLIP_H_PRIMITIVE: FlipHorizontalMutNodeDef = FlipHorizontalMutNodeDef {};
pub static FLIP_V: MutProtect<FlipVerticalMutNodeDef> =
    MutProtect { node: &FLIP_V_PRIMITIVE, fqn: "imazen.flip_vertical" };
pub static FLIP_H: MutProtect<FlipHorizontalMutNodeDef> =
    MutProtect { node: &FLIP_H_PRIMITIVE, fqn: "imazen.flip_horizontal" };
pub static APPLY_ORIENTATION: ApplyOrientationDef = ApplyOrientationDef {};
pub static NO_OP: NoOpDef = NoOpDef {};
pub static ROTATE_90: Rotate90Def = Rotate90Def {};
pub static ROTATE_180: Rotate180Def = Rotate180Def {};
pub static ROTATE_270: Rotate270Def = Rotate270Def {};
pub static TRANSPOSE: TransposeDef = TransposeDef {};
pub static TRANSVERSE: TransverseDef = TransverseDef {};

pub static TRANSPOSE_MUT: OrientMutDef =
    OrientMutDef { orientation: Orientation::Transpose, fqn: "imazen.transpose_mut" };
pub static ROTATE_90_MUT: OrientMutDef =
    OrientMutDef { orientation: Orientation::Rotate90, fqn: "imazen.rotate_90_mut" };
pub static ROTATE_270_MUT: OrientMutDef =
    OrientMutDef { orientation: Orientation::Rotate270, fqn: "imazen.rotate_270_mut" };
pub static TRANSVERSE_MUT: OrientMutDef =
    OrientMutDef { orientation: Orientation::Transverse, fqn: "imazen.transverse_mut" };

fn expand_to_orient(
    ctx: &mut OpCtxMut,
    ix: NodeIndex,
    parent: FrameInfo,
    orient_node: &'static OrientMutDef,
) -> Result<()> {
    let canvas_params = s::Node::CreateCanvas {
        w: parent.h as usize,
        h: parent.w as usize,
        format: parent.fmt,
        color: s::Color::Transparent,
    };
    let canvas = ctx.graph.add_node(Node::n(&CREATE_CANVAS, NodeParams::Json(canvas_params)));
    let orient = ctx.graph.add_node(Node::n(orient_node, NodeParams::None));
    ctx.graph.add_edge(canvas, orient, EdgeKind::Canvas).unwrap();
    ctx.replace_node_with_existing(ix, orient);
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ApplyOrientationDef;
impl NodeDef for ApplyOrientationDef {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}
impl NodeDefOneInputExpand for ApplyOrientationDef {
    fn fqn(&self) -> &'static str {
        "imazen.apply_orientation"
    }
    fn estimate(&self, p: &NodeParams, input: FrameEstimate) -> Result<FrameEstimate> {
        if let NodeParams::Json(s::Node::ApplyOrientation { flag }) = *p {
            input.map_frame(|info| {
                let swap = (5..=8).contains(&flag);
                Ok(FrameInfo {
                    w: if swap { info.h } else { info.w },
                    h: if swap { info.w } else { info.h },
                    ..info
                })
            })
        } else {
            Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need ApplyOrientation, got {:?}", p))
        }
    }

    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        p: NodeParams,
        _parent: FrameInfo,
    ) -> Result<()> {
        if let NodeParams::Json(s::Node::ApplyOrientation { flag }) = p {
            let replacement_nodes: Vec<&'static dyn NodeDef> = match flag {
                7 => vec![&TRANSVERSE],
                8 => vec![&ROTATE_270],
                6 => vec![&ROTATE_90],
                5 => vec![&TRANSPOSE],
                4 => vec![&FLIP_V],
                3 => vec![&ROTATE_180],
                2 => vec![&FLIP_H],
                _ => vec![],
            };
            ctx.replace_node(
                ix,
                replacement_nodes.iter().map(|v| Node::n(*v, NodeParams::None)).collect(),
            );
            Ok(())
        } else {
            Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need ApplyOrientation, got {:?}", p))
        }
    }
}

#[derive(Debug, Clone)]
pub struct TransposeDef;
impl NodeDef for TransposeDef {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}
impl NodeDefOneInputExpand for TransposeDef {
    fn fqn(&self) -> &'static str {
        "imazen.transpose"
    }
    fn estimate(&self, _p: &NodeParams, input: FrameEstimate) -> Result<FrameEstimate> {
        Ok(input.transpose())
    }
    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        _p: NodeParams,
        parent: FrameInfo,
    ) -> Result<()> {
        expand_to_orient(ctx, ix, parent, &TRANSPOSE_MUT)
    }
}

#[derive(Debug, Clone)]
pub struct TransverseDef;
impl NodeDef for TransverseDef {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}
impl NodeDefOneInputExpand for TransverseDef {
    fn fqn(&self) -> &'static str {
        "imazen.transverse"
    }
    fn estimate(&self, _p: &NodeParams, input: FrameEstimate) -> Result<FrameEstimate> {
        Ok(input.transpose())
    }
    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        _p: NodeParams,
        parent: FrameInfo,
    ) -> Result<()> {
        expand_to_orient(ctx, ix, parent, &TRANSVERSE_MUT)
    }
}

#[derive(Debug, Clone)]
pub struct NoOpDef;
impl NodeDef for NoOpDef {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}
impl NodeDefOneInputExpand for NoOpDef {
    fn fqn(&self) -> &'static str {
        "imazen.noop"
    }
    fn estimate(&self, _p: &NodeParams, input: FrameEstimate) -> Result<FrameEstimate> {
        Ok(input)
    }
    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        _p: NodeParams,
        _parent: FrameInfo,
    ) -> Result<()> {
        ctx.replace_node(ix, vec![]);
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct OrientMutDef {
    orientation: Orientation,
    fqn: &'static str,
}

impl NodeDef for OrientMutDef {
    fn as_one_input_one_canvas(&self) -> Option<&dyn NodeDefOneInputOneCanvas> {
        Some(self)
    }
}

impl NodeDefOneInputOneCanvas for OrientMutDef {
    fn fqn(&self) -> &'static str {
        self.fqn
    }
    fn validate_params(&self, _p: &NodeParams) -> Result<()> {
        Ok(())
    }

    fn render(
        &self,
        c: &Context,
        canvas_key: BitmapKey,
        input_key: BitmapKey,
        _p: &NodeParams,
    ) -> Result<()> {
        if input_key == canvas_key {
            panic!("Canvas and input must be different bitmaps for orientation transform!")
        }

        let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
        let mut canvas_bitmap = bitmaps.try_borrow_mut(canvas_key).map_err(|e| e.at(here!()))?;
        let input_bitmap = bitmaps
            .get(input_key)
            .ok_or_else(|| nerror!(crate::ErrorKind::BitmapKeyNotFound))?
            .try_borrow()
            .map_err(|_| nerror!(crate::ErrorKind::FailedBorrow))?;

        let stop = c.stop();
        let pulse = StopOnly::borrowed(&stop);
        let src_view = input_bitmap.as_pixel_view();
        let mut dst_view = canvas_bitmap.pixel_buf_mut().as_view_mut();

        zenpixels_convert::orient::apply_orientation_into_with_pulse(
            &src_view,
            self.orientation,
            &mut dst_view,
            Some(&pulse),
        )
        .map_err(|e| {
            let kind = match e.error() {
                ConvertError::Cancelled(StopReason::TimedOut) => {
                    crate::ErrorKind::OperationTimedOut
                }
                ConvertError::Cancelled(_) => crate::ErrorKind::OperationCancelled,
                ConvertError::DimensionMismatch => crate::ErrorKind::InvalidArgument,
                _ => crate::ErrorKind::InvalidOperation,
            };
            nerror!(kind.clone(), "Orientation {:?} failed: {}", self.orientation, e)
        })
    }
}

#[derive(Debug, Clone)]
pub struct FlipVerticalMutNodeDef;
impl NodeDef for FlipVerticalMutNodeDef {
    fn as_one_mutate_bitmap(&self) -> Option<&dyn NodeDefMutateBitmap> {
        Some(self)
    }
}
impl NodeDefMutateBitmap for FlipVerticalMutNodeDef {
    fn fqn(&self) -> &'static str {
        "imazen.flip_vertical_mutate"
    }
    fn mutate(&self, c: &Context, bitmap_key: BitmapKey, _p: &NodeParams) -> Result<()> {
        let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
        let mut bitmap = bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.at(here!()))?;

        crate::graphics::flip::flow_bitmap_rgba_flip_vertical_safe(&mut bitmap)
            .map_err(|e| e.at(here!()))?;

        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct FlipHorizontalMutNodeDef;
impl NodeDef for FlipHorizontalMutNodeDef {
    fn as_one_mutate_bitmap(&self) -> Option<&dyn NodeDefMutateBitmap> {
        Some(self)
    }
}
impl NodeDefMutateBitmap for FlipHorizontalMutNodeDef {
    fn fqn(&self) -> &'static str {
        "imazen.flip_horizontal_mutate"
    }
    fn mutate(&self, c: &Context, bitmap_key: BitmapKey, _p: &NodeParams) -> Result<()> {
        let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
        let mut bitmap = bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.at(here!()))?;
        crate::graphics::flip::flow_bitmap_rgba_flip_horizontal_safe(&mut bitmap)
            .map_err(|e| e.at(here!()))?;

        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Rotate90Def;
impl NodeDef for Rotate90Def {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}
impl NodeDefOneInputExpand for Rotate90Def {
    fn fqn(&self) -> &'static str {
        "imazen.rotate_90"
    }
    fn estimate(&self, _p: &NodeParams, input: FrameEstimate) -> Result<FrameEstimate> {
        Ok(input.transpose())
    }
    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        _p: NodeParams,
        parent: FrameInfo,
    ) -> Result<()> {
        expand_to_orient(ctx, ix, parent, &ROTATE_90_MUT)
    }
}

#[derive(Debug, Clone)]
pub struct Rotate270Def;
impl NodeDef for Rotate270Def {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}
impl NodeDefOneInputExpand for Rotate270Def {
    fn fqn(&self) -> &'static str {
        "imazen.rotate_270"
    }
    fn estimate(&self, _p: &NodeParams, input: FrameEstimate) -> Result<FrameEstimate> {
        Ok(input.transpose())
    }
    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        _p: NodeParams,
        parent: FrameInfo,
    ) -> Result<()> {
        expand_to_orient(ctx, ix, parent, &ROTATE_270_MUT)
    }
}

#[derive(Debug, Clone)]
pub struct Rotate180Def;
impl NodeDef for Rotate180Def {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}
impl NodeDefOneInputExpand for Rotate180Def {
    fn fqn(&self) -> &'static str {
        "imazen.rotate_180"
    }
    fn estimate(&self, _p: &NodeParams, input: FrameEstimate) -> Result<FrameEstimate> {
        Ok(input)
    }

    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        _p: NodeParams,
        _parent: FrameInfo,
    ) -> Result<()> {
        ctx.replace_node(
            ix,
            vec![
                Node::n(&FLIP_V as &dyn NodeDef, NodeParams::None),
                Node::n(&FLIP_H, NodeParams::None),
            ],
        );
        Ok(())
    }
}
