use crate::internal_prelude::works_everywhere::*;

use imageflow_types::{PixelFormat, PixelLayout};
use zenpixels::PixelRect;

use super::bitmaps::Bitmap;

#[allow(clippy::too_many_arguments)]
pub fn copy_rectangle(
    input: &mut Bitmap,
    canvas: &mut Bitmap,
    from_x: u32,
    from_y: u32,
    to_x: u32,
    to_y: u32,
    w: u32,
    h: u32,
) -> Result<()> {
    if w == 0
        || h == 0
        || input.w() <= from_x
        || input.h() <= from_y
        || from_x.checked_add(w).is_none_or(|end| input.w() < end)
        || from_y.checked_add(h).is_none_or(|end| input.h() < end)
        || to_x.checked_add(w).is_none_or(|end| canvas.w() < end)
        || to_y.checked_add(h).is_none_or(|end| canvas.h() < end)
    {
        return Err(nerror!(
            crate::ErrorKind::InvalidArgument,
            "Invalid argument to copy_rect. Canvas is {}x{}, Input is {}x{}, Arguments provided: {:?}",
            canvas.w(),
            canvas.h(),
            input.w(),
            input.h(),
            (from_x, from_y, to_x, to_y, w, h)
        ));
    }

    canvas.set_compositing(super::bitmaps::BitmapCompositing::BlendWithSelf);

    let canvas_layout = canvas.pixel_layout();
    let (mut canvas_fmt, input_fmt) = (
        canvas.pixel_format().map_err(|e| e.at(here!()))?,
        input.pixel_format().map_err(|e| e.at(here!()))?,
    );
    if canvas_fmt == PixelFormat::Bgr32 && input_fmt == PixelFormat::Bgra32 {
        canvas.normalize_unused_alpha().map_err(|e| e.at(here!()))?;
        canvas.set_alpha_meaningful(true);
        canvas_fmt = canvas.pixel_format().map_err(|e| e.at(here!()))?;
    }
    if input_fmt == PixelFormat::Bgr32 && canvas_fmt == PixelFormat::Bgra32 {
        input.normalize_unused_alpha()?;
    }

    let canvas_stride = canvas.stride();
    let input_stride = input.stride();
    let is_subrect = (from_x, from_y, w, h) != (0, 0, input.w(), input.h())
        || (to_x, to_y, w, h) != (0, 0, canvas.w(), canvas.h());
    let cropping_happened = input.is_cropped() || canvas.is_cropped() || is_subrect;

    if canvas_fmt == input_fmt
        || (canvas_fmt == PixelFormat::Bgra32 && input_fmt == PixelFormat::Bgr32)
    {
        // Fast whole-buffer copy only when neither bitmap is cropped/windowed and strides match.
        if !cropping_happened && input_stride == canvas_stride {
            let (from_slice, _) = input.as_strided();
            let (to_slice, _) = canvas.as_strided_mut();
            to_slice.copy_from_slice(from_slice);
        } else {
            let from_view =
                input.as_pixel_view().crop(PixelRect::new(from_x, from_y, w, h)).map_err(|_| {
                    nerror!(crate::ErrorKind::InvalidArgument, "Input window is not valid")
                })?;
            let mut canvas_view = canvas.as_pixel_view_mut();
            let mut to_view =
                canvas_view.crop_mut(PixelRect::new(to_x, to_y, w, h)).map_err(|_| {
                    nerror!(crate::ErrorKind::InvalidArgument, "Canvas window is not valid")
                })?;
            for (src_row, dst_row) in from_view.rows().zip(to_view.rows_mut()) {
                dst_row.copy_from_slice(src_row);
            }
        }
        Ok(())
    } else if input_fmt == PixelFormat::Bgr24 && canvas_layout == PixelLayout::RGBA {
        let from_view = input
            .as_pixel_view()
            .crop(PixelRect::new(from_x, from_y, w, h))
            .map_err(|_| nerror!(crate::ErrorKind::InvalidArgument, "Input window is not valid"))?;
        let mut canvas_view = canvas.as_pixel_view_mut();
        let mut to_view = canvas_view.crop_mut(PixelRect::new(to_x, to_y, w, h)).map_err(|_| {
            nerror!(crate::ErrorKind::InvalidArgument, "Canvas window is not valid")
        })?;
        for (src_row, dst_row) in from_view.rows().zip(to_view.rows_mut()) {
            garb::bytes::rgb_to_rgba(src_row, dst_row).map_err(|e| {
                nerror!(crate::ErrorKind::InvalidOperation, "Rgb24 -> Rgba32 copy failed: {:?}", e)
            })?;
        }
        Ok(())
    } else {
        Err(nerror!(
            crate::ErrorKind::InvalidOperation,
            "Cannot copy bytes from format {:?} to {:?}",
            input_fmt,
            canvas_fmt
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::bitmaps::BitmapCompositing;

    #[test]
    fn copy_rectangle_rgb24_to_rgba32_preserves_rgb_and_sets_alpha_ff() {
        let mut src =
            Bitmap::create_u8(4, 2, PixelLayout::RGB, false, BitmapCompositing::ReplaceSelf)
                .unwrap();
        let rgb_rows = [
            [10u8, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120],
            [15u8, 25, 35, 45, 55, 65, 75, 85, 95, 105, 115, 125],
        ];
        for (y, row) in src.rows_mut().enumerate() {
            row.copy_from_slice(&rgb_rows[y]);
        }
        let mut dst =
            Bitmap::create_u8(4, 2, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf)
                .unwrap();

        copy_rectangle(&mut src, &mut dst, 0, 0, 0, 0, 4, 2).unwrap();

        let rows: Vec<Vec<u8>> = dst.rows().map(|r| r.to_vec()).collect();
        assert_eq!(
            rows[0],
            vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255]
        );
        assert_eq!(
            rows[1],
            vec![15, 25, 35, 255, 45, 55, 65, 255, 75, 85, 95, 255, 105, 115, 125, 255]
        );
    }

    #[test]
    fn copy_rectangle_rejects_u32_overflow_without_panicking() {
        let mut src =
            Bitmap::create_u8(8, 8, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf)
                .unwrap();
        let mut dst =
            Bitmap::create_u8(8, 8, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf)
                .unwrap();

        let err = copy_rectangle(&mut src, &mut dst, 4, 0, 0, 0, u32::MAX - 2, 1)
            .expect_err("wrapping from_x + w must return InvalidArgument");
        assert_eq!(crate::ErrorKind::InvalidArgument, err.kind);

        let err_to = copy_rectangle(&mut src, &mut dst, 0, 0, 4, 0, u32::MAX - 2, 1)
            .expect_err("wrapping to_x + w must return InvalidArgument");
        assert_eq!(crate::ErrorKind::InvalidArgument, err_to.kind);
    }
}
