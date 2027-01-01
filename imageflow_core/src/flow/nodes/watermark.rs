use super::internal_prelude::*;
use imageflow_riapi::sizing::{AspectRatio, Layout, LayoutError};
use imageflow_types::{ConstraintMode, WatermarkConstraintBox, WatermarkConstraintMode};

pub static WATERMARK: WatermarkDef = WatermarkDef {};

#[derive(Debug, Clone)]
pub struct WatermarkDef;
impl WatermarkDef {
    /// Returns Ok(None) if the bounding box is not at least 1x1px
    fn get_bounding_box(
        w: u32,
        h: u32,
        fit_box: Option<imageflow_types::WatermarkConstraintBox>,
    ) -> Option<(i32, i32, i32, i32)> {
        match fit_box {
            None => Some((0, 0, w as i32, h as i32)),
            Some(imageflow_types::WatermarkConstraintBox::ImageMargins {
                left,
                top,
                right,
                bottom,
            })
            | Some(imageflow_types::WatermarkConstraintBox::CanvasMargins {
                left,
                top,
                right,
                bottom,
            }) => {
                if left.checked_add(right).is_some_and(|sum| sum < w)
                    && top.checked_add(bottom).is_some_and(|sum| sum < h)
                {
                    let (Ok(x1), Ok(y1), Ok(x2), Ok(y2)) = (
                        i32::try_from(left),
                        i32::try_from(top),
                        i32::try_from(w - right),
                        i32::try_from(h - bottom),
                    ) else {
                        return None;
                    };
                    Some((x1, y1, x2, y2))
                } else {
                    None
                }
            }
            Some(imageflow_types::WatermarkConstraintBox::ImagePercentage { x1, y1, x2, y2 })
            | Some(imageflow_types::WatermarkConstraintBox::CanvasPercentage { x1, y1, x2, y2 }) => {
                fn to_pixels(percent: f32, canvas: u32) -> i32 {
                    let ratio = percent.clamp(0f32, 100f32) / 100f32;
                    (ratio * canvas as f32).round() as i32
                }
                let x1 = to_pixels(x1, w);
                let y1 = to_pixels(y1, h);
                let x2 = to_pixels(x2, w);
                let y2 = to_pixels(y2, h);
                if x1 < x2 && y1 < y2 {
                    Some((x1, y1, x2, y2))
                } else {
                    None
                }
            }
        }
    }
    fn gravity1d(align_percentage: f32, inner: i32, outer: i32) -> Result<i32> {
        let ratio = align_percentage.clamp(0f32, 100f32) / 100f32;
        if outer < inner && inner < 1 || outer < 1 {
            Err(nerror!(ErrorKind::InvalidNodeParams, "Watermark fit_box does not work"))
        } else {
            Ok(((outer - inner) as f32 * ratio).round() as i32)
        }
    }

    fn obey_gravity(
        box_x1: i32,
        box_y1: i32,
        box_x2: i32,
        box_y2: i32,
        w: i32,
        h: i32,
        gravity: Option<imageflow_types::ConstraintGravity>,
    ) -> Result<(i32, i32)> {
        let (x, y) = match gravity {
            Some(imageflow_types::ConstraintGravity::Center) | None => (50f32, 50f32),
            Some(imageflow_types::ConstraintGravity::Percentage { x, y }) => (x, y),
        };
        Ok((
            Self::gravity1d(x, w, box_x2 - box_x1)? + box_x1,
            Self::gravity1d(y, h, box_y2 - box_y1)? + box_y1,
        ))
    }
}
impl NodeDef for WatermarkDef {
    fn as_one_input_expand(&self) -> Option<&dyn NodeDefOneInputExpand> {
        Some(self)
    }
}
impl NodeDefOneInputExpand for WatermarkDef {
    fn fqn(&self) -> &'static str {
        "imazen.watermark"
    }
    fn expand(
        &self,
        ctx: &mut OpCtxMut,
        ix: NodeIndex,
        params: NodeParams,
        input: FrameInfo,
    ) -> Result<()> {
        if let NodeParams::Json(s::Node::Watermark(watermark)) = params {
            let canvas_sufficient = input.w >= 0
                && input.h >= 0
                && u64::from(watermark.min_canvas_width.unwrap_or(0)) <= input.w as u64
                && u64::from(watermark.min_canvas_height.unwrap_or(0)) <= input.h as u64;
            if canvas_sufficient
                && let Some((box_x1, box_y1, box_x2, box_y2)) = WatermarkDef::get_bounding_box(
                    input.w as u32,
                    input.h as u32,
                    watermark.fit_box,
                )
            {
                let box_w = (box_x2 - box_x1) as u32;
                let box_h = (box_y2 - box_y1) as u32;

                let constraint = imageflow_types::Constraint {
                    mode: ConstraintMode::from(
                        watermark.fit_mode.unwrap_or(WatermarkConstraintMode::Within),
                    ),
                    w: Some(box_w),
                    h: Some(box_h),
                    hints: watermark.hints.clone(),
                    gravity: watermark.gravity,
                    canvas_color: None,
                };

                let watermark_info = ctx
                    .c
                    .get_scaled_rotated_image_info(watermark.io_id)
                    .map_err(|e| e.at(here!()))?;

                let constraint_results = imageflow_riapi::ir4::process_constraint(
                    watermark_info.image_width,
                    watermark_info.image_height,
                    &constraint,
                )
                .unwrap(); //TODO: fix unwrap

                let w = constraint_results.scale_to.width() as u32;
                let h = constraint_results.scale_to.height() as u32;
                let (x1, y1) = WatermarkDef::obey_gravity(
                    box_x1,
                    box_y1,
                    box_x2,
                    box_y2,
                    w as i32,
                    h as i32,
                    watermark.gravity,
                )?;

                let mut b = Vec::new();

                b.push(Node::from(imageflow_types::Node::Decode {
                    io_id: watermark.io_id,
                    commands: None,
                }));

                if let Some(c) = constraint_results.crop {
                    b.push(Node::from(s::Node::Crop { x1: c[0], y1: c[1], x2: c[2], y2: c[3] }));
                }

                let opacity = watermark.opacity.unwrap_or(1f32).clamp(0f32, 1f32);
                if opacity < 1f32 {
                    //ColorFilterSrgb pushes the EnableTransparency node if Alpha is used, so we don't need to do that here
                    b.push(Node::from(imageflow_types::Node::ColorFilterSrgb(
                        imageflow_types::ColorFilterSrgb::Alpha(opacity),
                    )));
                }

                b.push(Node::from(imageflow_types::Node::DrawImageExact {
                    x: x1 as u32,
                    y: y1 as u32,
                    w,
                    h,
                    blend: Some(imageflow_types::CompositingMode::Compose),
                    hints: constraint.hints,
                }));

                // Add the watermark chain
                let (_, draw_image) = ctx.add_nodes(b).unwrap();
                // Locate and add the canvas edge. If the parent canvas is shared with
                // sibling consumers, clone it first so drawing the watermark does not
                // mutate or consume the shared bitmap.
                let canvas = ctx.first_parent_input(ix).expect("watermark must have input node");
                let canvas_for_draw = if ctx.has_other_children(canvas, ix) {
                    let clone_ix = ctx.graph.add_node(Node::n(&CLONE, NodeParams::None));
                    ctx.graph.add_edge(canvas, clone_ix, EdgeKind::Input).unwrap();
                    clone_ix
                } else {
                    canvas
                };
                ctx.graph.add_edge(canvas_for_draw, draw_image, EdgeKind::Canvas).unwrap();
                // Add outbound nodes
                ctx.copy_edges_to(ix, draw_image, EdgeDirection::Outgoing);

                // Remove old node and old edges
                ctx.graph.remove_node(ix).unwrap();

                return Ok(());
            }
            // The bounding box was too small to draw the watermark
            ctx.delete_node_and_snap_together(ix);
            Ok(())
        } else {
            Err(nerror!(crate::ErrorKind::NodeParamsMismatch, "Need Watermark, got {:?}", params))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_bounding_box_rejects_u32_margin_overflow() {
        let fit_box = Some(WatermarkConstraintBox::ImageMargins {
            left: 4_000_000_000,
            top: 0,
            right: 300_000_000,
            bottom: 0,
        });
        assert_eq!(None, WatermarkDef::get_bounding_box(100, 100, fit_box));

        let fit_box_y = Some(WatermarkConstraintBox::CanvasMargins {
            left: 0,
            top: u32::MAX,
            right: 0,
            bottom: 1,
        });
        assert_eq!(None, WatermarkDef::get_bounding_box(100, 100, fit_box_y));
    }
}
