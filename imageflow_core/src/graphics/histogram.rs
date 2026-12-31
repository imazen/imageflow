use rgb::RGBA8;

use crate::graphics::prelude::*;

/// Populates an RGB histogram from an RGBA bitmap.
pub fn populate_histogram(
    bitmap: &Bitmap,
    histograms: &mut [[u64; 256]; 3],
) -> Result<(), FlowError> {
    let [r, g, b] = histograms;
    for row in bitmap.rows() {
        for pixel in bytemuck::cast_slice::<u8, RGBA8>(row) {
            r[pixel.r as usize] += 1;
            g[pixel.g as usize] += 1;
            b[pixel.b as usize] += 1;
        }
    }
    Ok(())
}
