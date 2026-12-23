#[macro_use]
mod common;

mod bmp;
mod cms_diagnostic;
mod color_conversion;
mod encoders;
mod icc_mismatch;
#[cfg(any(feature = "c-codecs", feature = "zen-codecs"))]
mod png_color_management;
mod robustness;
mod schema;
mod small_stack;
mod sync;
mod variation;
mod visuals;
