// ---------------------------------------------------------------------------
// Row-level pixel swizzle operations — thin wrappers around the `garb` crate.
//
// All callers pass correctly-sized buffers by construction, so we unwrap
// garb's Result returns. The debug_asserts document the size contracts.
// ---------------------------------------------------------------------------

/// Set the alpha channel of every RGBA pixel to 255. 4 bytes/pixel, in-place.
pub(crate) fn set_alpha_to_255(row: &mut [u8]) {
    debug_assert!(row.len().is_multiple_of(4), "RGBA row length must be a multiple of 4");
    garb::bytes::fill_alpha_rgba(row).unwrap();
}
