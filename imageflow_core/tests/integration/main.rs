#[macro_use]
mod common;

mod bmp;
mod c_zen_parity;
mod cms_diagnostic;
mod color_conversion;
mod encoders;
#[cfg(feature = "zen-codecs")]
mod graph_corpus;
#[cfg(feature = "zen-codecs")]
mod graph_parity;
mod icc_mismatch;
#[cfg(feature = "zen-codecs")]
mod png_color_management;
mod robustness;
mod schema;
mod small_stack;
mod sync;
mod variation;
mod visuals;
