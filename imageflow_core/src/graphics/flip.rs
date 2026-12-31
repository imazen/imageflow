use crate::graphics::bitmaps::Bitmap;
use crate::graphics::prelude::*;

/// Safely flip a bitmap vertically by swapping rows top-to-bottom in place.
pub fn flow_bitmap_rgba_flip_vertical_safe(b: &mut Bitmap) -> Result<(), FlowError> {
    let h = b.h() as usize;
    if h < 2 {
        return Ok(());
    }
    let row_bytes = b.w() as usize * b.bytes_per_pixel();
    let (data, stride) = b.as_strided_mut();
    let half = h / 2;
    let (top_half, bottom_half) = data.split_at_mut(half * stride);
    for y in 0..half {
        let top_start = y * stride;
        let bottom_y = (h - 1 - y) - half;
        let bottom_start = bottom_y * stride;
        top_half[top_start..top_start + row_bytes]
            .swap_with_slice(&mut bottom_half[bottom_start..bottom_start + row_bytes]);
    }
    Ok(())
}

/// Safely flip an RGBA bitmap horizontally by reversing each row's pixels in place.
pub fn flow_bitmap_rgba_flip_horizontal_safe(b: &mut Bitmap) -> Result<(), FlowError> {
    if b.pixel_layout() != PixelLayout::RGBA {
        return Err(nerror!(ErrorKind::InvalidArgument, "Bitmap is not RGBA"));
    }
    for row in b.rows_mut() {
        row.as_chunks_mut::<4>().0.reverse();
    }
    Ok(())
}
