#[macro_use]
mod common;

mod bmp;
mod c_zen_parity;
mod cms_diagnostic;
mod color_conversion;
mod encoders;
mod extra_formats;
#[cfg(feature = "zen-codecs")]
mod graph_corpus;
#[cfg(feature = "zen-codecs")]
mod graph_parity;
#[cfg(feature = "zen-codecs")]
mod hdr_tonemap;
mod icc_mismatch;
#[cfg(feature = "zen-codecs")]
mod png_color_management;
mod quirks;
mod robustness;
mod schema;
mod small_stack;
mod smart_crop;
mod sync;
mod visuals;
mod zensr_tests;
