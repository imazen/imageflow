pub(crate) mod aligned_buffer;
pub mod bitmaps;
pub(crate) mod blend;
pub mod color;
pub(crate) mod color_matrix;
pub(crate) mod copy_rect;
pub mod flip;
pub(crate) mod histogram;
pub mod lut;
pub(crate) mod rounded_corners;
pub mod scaling;
pub mod weights;
pub mod whitespace;

#[doc(hidden)]
mod prelude {
    pub(crate) use crate::errors::ErrorKind;
    pub(crate) use crate::FlowError;

    pub(crate) use crate::graphics::bitmaps::{Bitmap, BitmapWindowMut, ColorSpace, PixelLayout};
    pub(crate) use crate::graphics::color::{uchar_clamp_ff, ColorContext, WorkingFloatspace};

    pub(crate) use imageflow_types::PixelFormat;
}
