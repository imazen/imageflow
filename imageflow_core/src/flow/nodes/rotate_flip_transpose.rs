use super::internal_prelude::*;
use crate::graphics::bitmaps::Bitmap;
use enough::Stop;
use zenpixels::Orientation;
use zenpixels_convert::{ConvertError, StopOnly, StopReason};

pub static FLIP_V_PRIMITIVE: InPlaceOrientMutDef =
    InPlaceOrientMutDef { orientation: Orientation::FlipV, fqn: "imazen.flip_vertical_mutate" };
pub static FLIP_H_PRIMITIVE: InPlaceOrientMutDef =
    InPlaceOrientMutDef { orientation: Orientation::FlipH, fqn: "imazen.flip_horizontal_mutate" };
pub static ROTATE_180_PRIMITIVE: InPlaceOrientMutDef =
    InPlaceOrientMutDef { orientation: Orientation::Rotate180, fqn: "imazen.rotate_180_mutate" };

pub static FLIP_V: MutProtect<InPlaceOrientMutDef> =
    MutProtect { node: &FLIP_V_PRIMITIVE, fqn: "imazen.flip_vertical" };
pub static FLIP_H: MutProtect<InPlaceOrientMutDef> =
    MutProtect { node: &FLIP_H_PRIMITIVE, fqn: "imazen.flip_horizontal" };
pub static ROTATE_180: MutProtect<InPlaceOrientMutDef> =
    MutProtect { node: &ROTATE_180_PRIMITIVE, fqn: "imazen.rotate_180" };

pub static APPLY_ORIENTATION: ApplyOrientationDef = ApplyOrientationDef {};
pub static NO_OP: NoOpDef = NoOpDef {};

pub static TRANSPOSE_MUT: OrientMutDef =
    OrientMutDef { orientation: Orientation::Transpose, fqn: "imazen.transpose_mut" };
pub static ROTATE_90_MUT: OrientMutDef =
    OrientMutDef { orientation: Orientation::Rotate90, fqn: "imazen.rotate_90_mut" };
pub static ROTATE_270_MUT: OrientMutDef =
    OrientMutDef { orientation: Orientation::Rotate270, fqn: "imazen.rotate_270_mut" };
pub static TRANSVERSE_MUT: OrientMutDef =
    OrientMutDef { orientation: Orientation::Transverse, fqn: "imazen.transverse_mut" };

pub static TRANSPOSE: OrientExpandDef =
    OrientExpandDef { fqn: "imazen.transpose", mut_node: &TRANSPOSE_MUT };
pub static TRANSVERSE: OrientExpandDef =
    OrientExpandDef { fqn: "imazen.transverse", mut_node: &TRANSVERSE_MUT };
pub static ROTATE_90: OrientExpandDef =
    OrientExpandDef { fqn: "imazen.rotate_90", mut_node: &ROTATE_90_MUT };
pub static ROTATE_270: OrientExpandDef =
    OrientExpandDef { fqn: "imazen.rotate_270", mut_node: &ROTATE_270_MUT };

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
pub struct OrientExpandDef {
    fqn: &'static str,
    mut_node: &'static OrientMutDef,
}
impl NodeDef for OrientExpandDef {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}
impl NodeDefOneInputExpand for OrientExpandDef {
    fn fqn(&self) -> &'static str {
        self.fqn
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
        expand_to_orient(ctx, ix, parent, self.mut_node)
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
pub struct InPlaceOrientMutDef {
    orientation: Orientation,
    fqn: &'static str,
}

impl NodeDef for InPlaceOrientMutDef {
    fn as_one_mutate_bitmap(&self) -> Option<&dyn NodeDefMutateBitmap> {
        Some(self)
    }
}

impl NodeDefMutateBitmap for InPlaceOrientMutDef {
    fn fqn(&self) -> &'static str {
        self.fqn
    }
    fn mutate(&self, c: &Context, bitmap_key: BitmapKey, _p: &NodeParams) -> Result<()> {
        let bitmaps = c.borrow_bitmaps().map_err(|e| e.at(here!()))?;
        let mut bitmap = bitmaps.try_borrow_mut(bitmap_key).map_err(|e| e.at(here!()))?;
        let stop = c.stop();
        apply_in_place_orientation(&mut bitmap, self.orientation, &stop).map_err(|e| e.at(here!()))
    }
}

#[inline]
fn reverse_row_in_place(row: &mut [u8], bpp: usize) {
    match bpp {
        1 => row.reverse(),
        2 => row.as_chunks_mut::<2>().0.reverse(),
        3 => row.as_chunks_mut::<3>().0.reverse(),
        4 => row.as_chunks_mut::<4>().0.reverse(),
        _ => {
            let pixels = row.len() / bpp;
            for i in 0..pixels / 2 {
                let a = i * bpp;
                let b = (pixels - 1 - i) * bpp;
                let (left, right) = row.split_at_mut(b);
                left[a..a + bpp].swap_with_slice(&mut right[..bpp]);
            }
        }
    }
}

/// Apply a non-transposing orientation (`FlipV`, `FlipH`, `Rotate180`) in-place with
/// zero extra heap allocation across any pixel layout and cooperative cancellation.
pub(crate) fn apply_in_place_orientation(
    b: &mut Bitmap,
    orient: Orientation,
    stop: &dyn Stop,
) -> Result<()> {
    let w = b.w() as usize;
    let h = b.h() as usize;
    let bpp = b.bytes_per_pixel();
    if w == 0 || h == 0 || bpp == 0 {
        return Ok(());
    }
    let row_bytes = w * bpp;
    let (data, stride) = b.as_strided_mut();

    match orient {
        Orientation::Identity => Ok(()),
        Orientation::FlipH => {
            for y in 0..h {
                if y & 63 == 0 {
                    stop.check().map_err(|r| FlowError::from(r).at(here!()))?;
                }
                let start = y * stride;
                reverse_row_in_place(&mut data[start..start + row_bytes], bpp);
            }
            Ok(())
        }
        Orientation::FlipV | Orientation::Rotate180 => {
            let reverse_pixels = orient == Orientation::Rotate180;
            let half = h / 2;
            if half > 0 {
                let (top_half, bottom_half) = data.split_at_mut(half * stride);
                for y in 0..half {
                    if y & 63 == 0 {
                        stop.check().map_err(|r| FlowError::from(r).at(here!()))?;
                    }
                    let top_start = y * stride;
                    let bottom_y = (h - 1 - y) - half;
                    let bottom_start = bottom_y * stride;
                    let top_row = &mut top_half[top_start..top_start + row_bytes];
                    let bot_row = &mut bottom_half[bottom_start..bottom_start + row_bytes];
                    top_row.swap_with_slice(bot_row);
                    if reverse_pixels {
                        reverse_row_in_place(top_row, bpp);
                        reverse_row_in_place(bot_row, bpp);
                    }
                }
            }
            if reverse_pixels && h % 2 == 1 {
                let mid = half * stride;
                reverse_row_in_place(&mut data[mid..mid + row_bytes], bpp);
            }
            Ok(())
        }
        _ => Err(nerror!(
            crate::ErrorKind::InvalidArgument,
            "Orientation {:?} cannot be applied in-place",
            orient
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::bitmaps::{Bitmap, BitmapCompositing};
    use imageflow_types::PixelLayout;

    #[test]
    fn in_place_orientations_match_zenpixels_convert() {
        let dims = [(1, 1), (5, 7), (8, 6)];
        let layouts = [PixelLayout::RGBA, PixelLayout::RGB, PixelLayout::Gray];
        let orients = [Orientation::FlipH, Orientation::FlipV, Orientation::Rotate180];

        for &(w, h) in &dims {
            for &layout in &layouts {
                let mut src =
                    Bitmap::create_u8(w, h, layout, true, BitmapCompositing::ReplaceSelf).unwrap();
                let bpp = src.bytes_per_pixel();
                for y in 0..h {
                    let row = src.row_mut(y).unwrap();
                    for x in 0..w as usize {
                        for c in 0..bpp {
                            row[x * bpp + c] = ((x * 37 + y as usize * 17 + c * 53) & 0xFF) as u8;
                        }
                    }
                }

                for &orient in &orients {
                    let expected =
                        zenpixels_convert::orient::apply_orientation(&src.as_pixel_view(), orient)
                            .unwrap();
                    let mut actual =
                        Bitmap::create_u8(w, h, layout, true, BitmapCompositing::ReplaceSelf)
                            .unwrap();
                    for y in 0..h {
                        actual.row_mut(y).unwrap().copy_from_slice(src.row(y).unwrap());
                    }
                    apply_in_place_orientation(&mut actual, orient, &enough::Unstoppable).unwrap();

                    let exp_view = expected.as_view();
                    let act_view = actual.as_pixel_view();
                    for y in 0..h {
                        assert_eq!(
                            act_view.row(y),
                            exp_view.row(y),
                            "mismatch for {w}x{h} {layout:?} {orient:?} row {y}"
                        );
                    }
                }
            }
        }
    }
}
