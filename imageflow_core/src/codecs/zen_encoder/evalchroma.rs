use crate::{ErrorKind, FlowError, Result};
use zenpixels_convert::RowPlan;

/// Evaluate `evalchroma::adjust_sampling` over matted `RGB8` pixels using a 3-row
/// sliding `RowPlan` ring buffer (`3 * w * 3` bytes) instead of materializing a full
/// matted frame. Matches `evalchroma::adjust_sampling` (Apache-2.0 OR MIT) bit-for-bit.
#[cfg(feature = "zen-codecs")]
pub(super) fn evalchroma_matted_subsampling(
    src: &[u8],
    w: usize,
    h: usize,
    src_stride: usize,
    row_plan: &RowPlan,
    mut subsampling: evalchroma::PixelSize,
    chroma_quality: f32,
) -> Result<evalchroma::PixelSize> {
    #[inline]
    fn rgb_to_cbcr_q(px: &[u8]) -> (u16, u16, u16) {
        let r = i16::from(px[0]);
        let g = i16::from(px[1]);
        let b = i16::from(px[2]);
        let y = (3 * r + 5 * g + b) as u16;
        let cb = 3 * b - 2 * g - r;
        let cr = 6 * r - 5 * g - b;
        if cr >= 0 {
            (y, (cb + 3 * 255) as u16, (cr + 6 * 255) as u16)
        } else {
            (y, (cb / 2 + 3 * 255) as u16, (cr / 2 + 6 * 255) as u16)
        }
    }

    #[inline]
    fn gradient_diff(c0: (u16, u16, u16), r1: &[u8], c2: (u16, u16, u16)) -> (u32, u32) {
        let c1 = rgb_to_cbcr_q(r1);
        let cb_d = i32::from(c0.1 + c2.1) - 2 * i32::from(c1.1);
        let cr_d = i32::from(c0.2 + c2.2) - 2 * i32::from(c1.2);
        let y_max = 9 * 255;
        let contrast_boost = i32::from(y_max - (y_max / 2 - c1.0 as i16).abs());
        let edge = i32::from((c0.0 as i16 - c2.0 as i16).abs());
        let no_edge_boost = i32::from(y_max) * 2 - edge;
        let boost = (no_edge_boost + contrast_boost) as u32 / 32;
        let cb_diff = cb_d.pow(2) as u32 * boost / 128;
        let cr_diff = cr_d.pow(2) as u32 * boost / 128;
        (cb_diff, cr_diff)
    }

    #[inline]
    fn adjust_ch(
        w: usize,
        h: usize,
        mut sampling: (u8, u8),
        threshold: u32,
        mut horiz: u32,
        mut vert: u32,
    ) -> (u8, u8) {
        if horiz == 0 {
            sampling.0 = 2;
        }
        if vert == 0 {
            sampling.1 = 2;
        }
        match w {
            0..=100 => horiz *= 2,
            101..=1920 => {}
            _ => horiz /= 2,
        }
        match h {
            0..=100 => vert *= 2,
            101..=1600 => {}
            _ => vert /= 2,
        }
        if horiz > 40 * threshold {
            sampling.0 = 1;
        }
        if vert > 32 * threshold {
            sampling.1 = 1;
        }
        if sampling == (2, 2) && vert + horiz > 64 * threshold {
            sampling = (2, 1);
        }
        sampling
    }

    if w <= 8 {
        subsampling.cb.0 = 1;
        subsampling.cr.0 = 1;
    }
    if h <= 8 {
        subsampling.cb.1 = 1;
        subsampling.cr.1 = 1;
    }
    if !(subsampling.cb.0 >= 2
        || subsampling.cb.1 >= 2
        || subsampling.cr.0 >= 2
        || subsampling.cr.1 >= 2)
    {
        return Ok(subsampling);
    }

    let threshold = (130.0 - chroma_quality * 1.21).powf(1.56) as u32;
    if h < 3 || w < 3 {
        return Ok(evalchroma::PixelSize {
            cb: adjust_ch(w, h, subsampling.cb, threshold * 9 / 8, 0, 0),
            cr: adjust_ch(w, h, subsampling.cr, threshold, 0, 0),
        });
    }

    let break_if_exceeds = 60 * threshold;
    let src_row_bytes = w.checked_mul(4).ok_or_else(|| err_oom!())?;
    let rgb_row_bytes = w.checked_mul(3).ok_or_else(|| err_oom!())?;
    let mut ring = Vec::new();
    let ring_bytes = rgb_row_bytes.checked_mul(3).ok_or_else(|| err_oom!())?;
    ring.try_reserve_exact(ring_bytes).map_err(|_| err_oom!())?;
    ring.resize(ring_bytes, 0);

    let convert = |y: usize, dst: &mut [u8]| -> Result<()> {
        let s = y * src_stride;
        row_plan.convert_row(&src[s..s + src_row_bytes], dst, w as u32).map_err(|e| {
            FlowError::from_at_error(ErrorKind::ImageEncodingError, "evalchroma row convert", &e)
        })
    };

    let (r0_slice, rest) = ring.split_at_mut(rgb_row_bytes);
    let (r1_slice, r2_slice) = rest.split_at_mut(rgb_row_bytes);
    convert(0, r0_slice)?;
    convert(1, r1_slice)?;
    convert(2, r2_slice)?;

    let mut sumh = (0usize, 0usize);
    let mut sumv = (0usize, 0usize);
    let mut max_sumv = (0u32, 0u32);
    let mut max_sumh = (0u32, 0u32);
    let mut fragment_height = 0usize;
    let fragment_max_height = if h > 128 { h.div_ceil(6) } else { h.div_ceil(4).max(16) };

    let mut next_y = 3usize;
    // Rotate indices into the 3-row ring without copying row2 -> row0.
    let (mut i0, mut i1, mut i2) = (0usize, 1usize, 2usize);
    loop {
        let row0 = &ring[i0 * rgb_row_bytes..(i0 + 1) * rgb_row_bytes];
        let row1 = &ring[i1 * rgb_row_bytes..(i1 + 1) * rgb_row_bytes];
        let row2 = &ring[i2 * rgb_row_bytes..(i2 + 1) * rgb_row_bytes];

        let mut c0 = rgb_to_cbcr_q(&row0[0..3]);
        for pair in 0..(w - 2) / 2 {
            let x = pair * 2;
            let a0 = c0;
            let b0 = &row0[(x + 1) * 3..(x + 2) * 3];
            c0 = rgb_to_cbcr_q(&row0[(x + 2) * 3..(x + 3) * 3]);
            let a1 = &row1[x * 3..(x + 1) * 3];
            let a2 = rgb_to_cbcr_q(&row2[x * 3..(x + 1) * 3]);

            let gh = gradient_diff(a0, b0, c0);
            let gv = gradient_diff(a0, a1, a2);
            sumh.0 += gh.0 as usize;
            sumh.1 += gh.1 as usize;
            sumv.0 += gv.0 as usize;
            sumv.1 += gv.1 as usize;
        }

        fragment_height += 1;
        if fragment_height >= fragment_max_height {
            max_sumh.0 = max_sumh.0.max((sumh.0 / (fragment_height * w)) as u32);
            max_sumh.1 = max_sumh.1.max((sumh.1 / (fragment_height * w)) as u32);
            max_sumv.0 = max_sumv.0.max((sumv.0 / (fragment_height * w)) as u32);
            max_sumv.1 = max_sumv.1.max((sumv.1 / (fragment_height * w)) as u32);
            if (max_sumv.0 > break_if_exceeds || max_sumh.0 > break_if_exceeds)
                && (max_sumv.1 > break_if_exceeds || max_sumh.1 > break_if_exceeds)
            {
                break;
            }
            sumh = (0, 0);
            sumv = (0, 0);
            fragment_height = 0;
        }

        if next_y + 1 >= h {
            break;
        }
        // Old row2 becomes new row0; old row0/row1 slots receive next_y and next_y + 1.
        let new_i0 = i2;
        let new_i1 = i0;
        let new_i2 = i1;
        convert(next_y, &mut ring[new_i1 * rgb_row_bytes..(new_i1 + 1) * rgb_row_bytes])?;
        convert(next_y + 1, &mut ring[new_i2 * rgb_row_bytes..(new_i2 + 1) * rgb_row_bytes])?;
        i0 = new_i0;
        i1 = new_i1;
        i2 = new_i2;
        next_y += 2;
    }

    if fragment_height > 16 {
        max_sumh.0 = max_sumh.0.max((sumh.0 / (fragment_height * w)) as u32);
        max_sumh.1 = max_sumh.1.max((sumh.1 / (fragment_height * w)) as u32);
        max_sumv.0 = max_sumv.0.max((sumv.0 / (fragment_height * w)) as u32);
        max_sumv.1 = max_sumv.1.max((sumv.1 / (fragment_height * w)) as u32);
    }

    Ok(evalchroma::PixelSize {
        cb: adjust_ch(w, h, subsampling.cb, threshold * 9 / 8, max_sumh.0, max_sumv.0),
        cr: adjust_ch(w, h, subsampling.cr, threshold, max_sumh.1, max_sumv.1),
    })
}
