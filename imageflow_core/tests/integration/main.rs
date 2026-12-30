#[macro_use]
mod common;

mod bmp;
mod c_zen_parity;
mod cms_diagnostic;
mod color_conversion;
mod encoders;
mod icc_mismatch;
#[cfg(any(all(feature = "c-codecs", not(feature = "forbid-c")), feature = "zen-codecs"))]
mod png_color_management;
mod robustness;
mod schema;
mod small_stack;
mod sync;
mod variation;
mod visuals;
