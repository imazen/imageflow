// These -sys crates are dependencies solely for native library linking.
// `extern crate` is required to force the linker to include their native libraries,
// since no Rust API is used from them (edition 2021 only auto-links crates that are referenced).
#[cfg(all(feature = "c-libs", not(feature = "forbid-c")))]
extern crate lcms2_sys;
#[cfg(all(feature = "c-libs", not(feature = "forbid-c")))]
extern crate libc;
#[cfg(all(feature = "c-libs", not(feature = "forbid-c")))]
extern crate libpng_sys;
#[cfg(all(feature = "c-libs", not(feature = "forbid-c")))]
extern crate libz_sys;
#[cfg(all(feature = "c-libs", not(feature = "forbid-c")))]
extern crate mozjpeg_sys;
