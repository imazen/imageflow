use crate::ffi::PixelFormat;
use crate::{ErrorKind, FlowError};
#[cfg(test)]
use imageflow_helpers::colors::Color32;
use rgb::RGBA8;
use slotmap::*;
use std::cell::{Ref, RefCell, RefMut};
use zenpixels::{
    AlphaMode, BufferError, ChannelOrder, ColorSpace as ZenColorSpace, PixelBuf,
    PixelFormat as ZenPixelFormat, PixelRect, PixelView, PixelViewMut, RowAlign, Rows, RowsMut,
    SampleLayout, SampleType,
};
use zenpixels_convert::{ConvertPolicy, RowPlan};

new_key_type! {
    pub struct BitmapKey;
}

pub struct BitmapsContainer {
    map: ::slotmap::DenseSlotMap<BitmapKey, RefCell<Bitmap>>,
}

impl BitmapsContainer {
    pub fn with_capacity(capacity: usize) -> BitmapsContainer {
        BitmapsContainer {
            map: ::slotmap::DenseSlotMap::<BitmapKey, RefCell<Bitmap>>::with_capacity_and_key(
                capacity,
            ),
        }
    }
    pub fn with_default_capacity() -> BitmapsContainer {
        Self::with_capacity(Self::default_capacity())
    }
    pub fn default_capacity() -> usize {
        3
    }
    pub fn get(&self, key: BitmapKey) -> Option<&RefCell<Bitmap>> {
        self.map.get(key)
    }

    pub fn try_borrow(&self, key: BitmapKey) -> Result<Ref<'_, Bitmap>, FlowError> {
        let lookup = self.get(key);
        if lookup.is_none() {
            let keys =
                self.map.keys().map(|key| format!("{:?}", key)).collect::<Vec<String>>().join(",");
            return Err(nerror!(
                ErrorKind::BitmapKeyNotFound,
                "Could not find key {:?} in slotmap {:p} of length {:?} and keys {:?}",
                key,
                &self.map,
                self.map.len(),
                keys
            ));
        }
        lookup.unwrap().try_borrow().map_err(|_| nerror!(ErrorKind::FailedBorrow))
    }

    pub fn try_borrow_mut(&self, key: BitmapKey) -> Result<RefMut<'_, Bitmap>, FlowError> {
        let lookup = self.get(key);
        if lookup.is_none() {
            let keys =
                self.map.keys().map(|key| format!("{:?}", key)).collect::<Vec<String>>().join(",");
            return Err(nerror!(
                ErrorKind::BitmapKeyNotFound,
                "Could not find key {:?} in slotmap {:p} of length {:?} and keys {:?}",
                key,
                &self.map,
                self.map.len(),
                keys
            ));
        }
        lookup.unwrap().try_borrow_mut().map_err(|_| nerror!(ErrorKind::FailedBorrow))
    }

    pub fn free(&mut self, key: BitmapKey) -> bool {
        self.map.remove(key).is_some()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = BitmapKey> + '_ {
        self.map.keys()
    }

    pub fn insert_bitmap(&mut self, bitmap: Bitmap) -> BitmapKey {
        self.map.insert(RefCell::new(bitmap))
    }

    pub fn create_bitmap_u8(
        &mut self,
        w: u32,
        h: u32,
        pixel_layout: PixelLayout,
        alpha_meaningful: bool,
        compose: BitmapCompositing,
    ) -> Result<BitmapKey, FlowError> {
        let key = self.map.insert(RefCell::new(Bitmap::create_u8(
            w,
            h,
            pixel_layout,
            alpha_meaningful,
            compose,
        )?));
        Ok(key)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum BitmapCompositing {
    ReplaceSelf,
    BlendWithSelf,
    BlendWithMatte(imageflow_types::Color),
}
pub use imageflow_types::PixelLayout;

fn make_zen_pixel_format(pixel_layout: PixelLayout, alpha_meaningful: bool) -> ZenPixelFormat {
    match pixel_layout {
        PixelLayout::RGBA if alpha_meaningful => ZenPixelFormat::RGBA8_SRGB,
        PixelLayout::RGBA => ZenPixelFormat::RGBX8_SRGB,
        PixelLayout::RGB => ZenPixelFormat::RGB8_SRGB,
        PixelLayout::Gray => ZenPixelFormat::GRAY8_SRGB,
    }
}

/// Build a `RowPlan` that adapts `src_format`'s sample layout/depth/alpha into
/// straight `RGBA8_SRGB` without applying ICC/CICP color transforms (CMS runs
/// separately in `codecs::cms::transform_to_srgb`).
pub(crate) fn layout_adapt_row_plan(src_format: &ZenPixelFormat) -> Result<RowPlan, FlowError> {
    let layout = src_format.layout();
    let alpha = if layout.order().has_alpha_slot() {
        match src_format.color().alpha() {
            AlphaMode::None => AlphaMode::Straight,
            other => other,
        }
    } else {
        AlphaMode::None
    };
    let srgb_cs = match layout.order() {
        ChannelOrder::Gray | ChannelOrder::GrayAlpha => ZenColorSpace::GRAY_SRGB.with_alpha(alpha),
        _ => ZenColorSpace::SRGB.with_alpha(alpha),
    };
    let relabeled = ZenPixelFormat::new(layout, srgb_cs).map_err(|e| {
        FlowError::from_at_error(ErrorKind::ImageDecodingError, "layout adapt format", &e)
    })?;
    RowPlan::build(relabeled, ZenPixelFormat::RGBA8_SRGB, &ConvertPolicy::permissive(), None)
        .map_err(|e| {
            FlowError::from_at_error(ErrorKind::ImageDecodingError, "layout adapt RowPlan", &e)
        })
}

/// Copy decoded pixels from a `PixelView` into a strided 4bpp RGBA destination buffer.
fn copy_pixel_view_to_bitmap(
    dst: &mut [u8],
    dst_stride: usize,
    ps: &PixelView<'_>,
) -> Result<(), FlowError> {
    let w = ps.width();
    let h = ps.height();
    let layout = ps.format().layout();
    let row_bytes = w as usize * 4;

    // Inverted CMYK (Adobe/libjpeg convention): pass through bytes verbatim into
    // the 4bpp bitmap slot — the downstream CMS stage (`SourceProfile::CmykIcc`)
    // interprets the inverted CMYK bytes directly.
    if layout.sample() == SampleType::U8 && layout.order() == ChannelOrder::CmykInverted {
        for y in 0..h {
            let src_row = ps.row(y);
            let dst_start = y as usize * dst_stride;
            dst[dst_start..dst_start + row_bytes].copy_from_slice(&src_row[..row_bytes]);
        }
        return Ok(());
    }
    if layout.sample() == SampleType::U8 && layout.order() == ChannelOrder::Cmyk {
        for y in 0..h {
            let src_row = ps.row(y);
            let dst_start = y as usize * dst_stride;
            for (d, &s) in
                dst[dst_start..dst_start + row_bytes].iter_mut().zip(&src_row[..row_bytes])
            {
                *d = 255 - s;
            }
        }
        return Ok(());
    }

    let plan = layout_adapt_row_plan(ps.format())?;
    for y in 0..h {
        let src_row = ps.row(y);
        let dst_start = y as usize * dst_stride;
        plan.convert_row(src_row, &mut dst[dst_start..dst_start + row_bytes], w).map_err(|e| {
            FlowError::from_at_error(ErrorKind::ImageDecodingError, "decode row adapt", &e)
        })?;
    }
    Ok(())
}

/// Apply a matte color to a packed RGBA8 byte slice in place in linear light via
/// `linear-srgb` + `zenblend` using stack-only 64-pixel tiles (zero heap allocation).
pub(crate) fn apply_matte_rgba_bytes(
    bytes: &mut [u8],
    matte_color: imageflow_types::Color,
) -> Result<(), FlowError> {
    let matte = matte_color.to_color_32().map_err(|e| FlowError::from(e).track())?.to_rgba8();
    apply_matte_rgba8_slice(bytes, matte);
    Ok(())
}

fn apply_matte_rgba8_slice(bytes: &mut [u8], matte: RGBA8) {
    const TILE_PX: usize = 64;
    let ma = f32::from(matte.a) / 255.0;
    let matte_premul = [
        linear_srgb::default::srgb_u8_to_linear(matte.r) * ma,
        linear_srgb::default::srgb_u8_to_linear(matte.g) * ma,
        linear_srgb::default::srgb_u8_to_linear(matte.b) * ma,
        ma,
    ];
    let opaque_matte = matte.a == 255;
    let mut tile = [0.0f32; TILE_PX * 4];
    let len = bytes.len() & !3;
    for chunk in bytes[..len].chunks_mut(TILE_PX * 4) {
        let n = chunk.len();
        let fg = &mut tile[..n];
        linear_srgb::default::srgb_u8_to_linear_premultiply_rgba_slice(chunk, fg);
        if opaque_matte {
            zenblend::blend_row_solid_opaque(fg, &matte_premul, zenblend::BlendMode::SrcOver);
        } else {
            zenblend::blend_row_solid(fg, &matte_premul, zenblend::BlendMode::SrcOver);
        }
        linear_srgb::default::unpremultiply_linear_to_srgb_rgba_slice(fg);
        for (f_px, c_px) in fg.as_chunks::<4>().0.iter().zip(chunk.as_chunks_mut::<4>().0) {
            c_px[0] = (f_px[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            c_px[1] = (f_px[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            c_px[2] = (f_px[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            c_px[3] = (f_px[3].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        }
    }
}

pub struct Bitmap {
    pixels: Option<PixelBuf>,
    compose: BitmapCompositing,
    cropped: bool,
}

impl Bitmap {
    #[inline]
    pub fn pixel_buf(&self) -> &PixelBuf {
        self.pixels.as_ref().expect("Bitmap pixel buffer missing")
    }
    #[inline]
    pub fn pixel_buf_mut(&mut self) -> &mut PixelBuf {
        self.pixels.as_mut().expect("Bitmap pixel buffer missing")
    }
    #[inline]
    pub fn as_pixel_view(&self) -> PixelView<'_> {
        self.pixel_buf().as_view()
    }
    #[inline]
    pub fn as_pixel_view_mut(&mut self) -> PixelViewMut<'_> {
        self.pixel_buf_mut().as_view_mut()
    }
    #[inline]
    pub fn as_strided(&self) -> (&[u8], usize) {
        self.pixel_buf().as_strided().expect("Bitmap PixelBuf is always single-slab")
    }
    #[inline]
    pub fn as_strided_mut(&mut self) -> (&mut [u8], usize) {
        self.pixel_buf_mut().as_strided_mut().expect("Bitmap PixelBuf is always single-slab")
    }
    #[inline]
    pub fn w(&self) -> u32 {
        self.pixel_buf().width()
    }
    #[inline]
    pub fn h(&self) -> u32 {
        self.pixel_buf().height()
    }
    #[inline]
    pub fn w_i32(&self) -> i32 {
        i32::try_from(self.w())
            .unwrap_or_else(|_| panic!("Bitmap width {} is too large to fit in a i32", self.w()))
    }
    #[inline]
    pub fn h_i32(&self) -> i32 {
        i32::try_from(self.h())
            .unwrap_or_else(|_| panic!("Bitmap height {} is too large to fit in a i32", self.h()))
    }
    #[inline]
    pub fn size(&self) -> (usize, usize) {
        (self.w() as usize, self.h() as usize)
    }
    #[inline]
    pub fn stride(&self) -> usize {
        self.as_strided().1
    }
    #[inline]
    pub fn bytes_per_pixel(&self) -> usize {
        self.pixel_buf().format().layout().bytes_per_pixel()
    }
    #[inline]
    pub fn pixel_layout(&self) -> PixelLayout {
        match self.pixel_buf().format().layout().order() {
            ChannelOrder::Rgba | ChannelOrder::Rgbx => PixelLayout::RGBA,
            ChannelOrder::Rgb => PixelLayout::RGB,
            ChannelOrder::Gray => PixelLayout::Gray,
            other => unreachable!("unsupported Bitmap ChannelOrder {:?}", other),
        }
    }
    #[inline]
    pub fn alpha_meaningful(&self) -> bool {
        self.pixel_buf().format().layout().order() == ChannelOrder::Rgba
    }
    #[inline]
    pub fn set_alpha_meaningful(&mut self, value: bool) {
        if self.pixel_layout() != PixelLayout::RGBA || self.alpha_meaningful() == value {
            return;
        }
        let new_fmt = make_zen_pixel_format(PixelLayout::RGBA, value);
        let owned = self.pixels.take().expect("Bitmap pixel buffer missing");
        self.pixels = Some(
            owned
                .relabel_format(new_fmt)
                .expect("RGBA <-> RGBX relabel preserves sample, packing, and bpp"),
        );
    }
    #[inline]
    pub fn pixel_format(&self) -> Result<PixelFormat, FlowError> {
        Ok(match (self.pixel_layout(), self.alpha_meaningful()) {
            (PixelLayout::RGB, _) => PixelFormat::Bgr24,
            (PixelLayout::RGBA, true) => PixelFormat::Bgra32,
            (PixelLayout::RGBA, false) => PixelFormat::Bgr32,
            (PixelLayout::Gray, _) => PixelFormat::Gray8,
        })
    }
    #[inline]
    pub fn is_cropped(&self) -> bool {
        self.cropped
    }
    #[inline]
    pub fn compose(&self) -> &BitmapCompositing {
        &self.compose
    }
    #[inline]
    pub fn set_compositing(&mut self, value: BitmapCompositing) {
        self.compose = value;
    }

    /// Resolve the effective compositing mode for drawing onto this canvas.
    pub(crate) fn resolve_draw_compositing(&self, compose: bool) -> BitmapCompositing {
        match &self.compose {
            BitmapCompositing::ReplaceSelf if compose => BitmapCompositing::BlendWithSelf,
            BitmapCompositing::BlendWithMatte(_)
                if !compose
                    && self.pixel_layout() == PixelLayout::RGBA
                    && self.alpha_meaningful() =>
            {
                BitmapCompositing::ReplaceSelf
            }
            other => other.clone(),
        }
    }

    pub fn frame_info(&self) -> crate::flow::definitions::FrameInfo {
        crate::flow::definitions::FrameInfo {
            w: self.w() as i32,
            h: self.h() as i32,
            fmt: self
                .pixel_format()
                .expect("Only call frame_info() on classic bitmap_bgra formats"),
        }
    }

    #[inline]
    pub fn row(&self, y: u32) -> Option<&[u8]> {
        if y >= self.h() {
            None
        } else {
            Some(self.pixel_buf().row(y))
        }
    }
    #[inline]
    pub fn row_mut(&mut self, y: u32) -> Option<&mut [u8]> {
        if y >= self.h() {
            None
        } else {
            Some(self.pixel_buf_mut().row_mut(y))
        }
    }
    #[inline]
    pub fn rows(&self) -> Rows<'_> {
        self.pixel_buf().rows()
    }
    #[inline]
    pub fn rows_mut(&mut self) -> RowsMut<'_> {
        self.pixel_buf_mut().rows_mut()
    }

    pub fn get_pixel_rgba8(&self, x: u32, y: u32) -> Option<RGBA8> {
        if self.bytes_per_pixel() != 4 || x >= self.w() || y >= self.h() {
            return None;
        }
        let row = self.pixel_buf().row(y);
        let idx = x as usize * 4;
        Some(RGBA8::new(row[idx], row[idx + 1], row[idx + 2], row[idx + 3]))
    }

    pub fn fill_rect(
        &mut self,
        x: u32,
        y: u32,
        x2: u32,
        y2: u32,
        color: &imageflow_types::Color,
    ) -> Result<(), FlowError> {
        let color_srgb_argb = color.to_color_32()?;
        self.fill_rectangle(color_srgb_argb, x, y, x2, y2).map_err(|e| e.track())
    }

    pub fn fill_rectangle(
        &mut self,
        color: imageflow_helpers::colors::Color32,
        x: u32,
        y: u32,
        x2: u32,
        y2: u32,
    ) -> Result<(), FlowError> {
        if matches!(self.compose, BitmapCompositing::BlendWithMatte(_))
            && (x, y, x2, y2) != (0, 0, self.w(), self.h())
        {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Cannot draw a rectangle on a sub-rectangle of a bitmap in BlendWithMatte mode"
            ));
        }
        if y2 == y || x2 == x {
            return Ok(());
        }
        if y2 < y || x2 < x || x2 > self.w() || y2 > self.h() {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Coordinates {},{} {},{} must be within image dimensions {}x{}",
                x,
                y,
                x2,
                y2,
                self.w(),
                self.h()
            ));
        }
        if self.pixel_layout() != PixelLayout::RGBA {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Only RGBA supported for fill_rectangle"
            ));
        }
        let rgba = color.to_rgba8();
        let px = [rgba.r, rgba.g, rgba.b, rgba.a];
        let mut view = self.as_pixel_view_mut();
        let mut sub = view
            .crop_mut(PixelRect::new(x, y, x2 - x, y2 - y))
            .map_err(|_| nerror!(ErrorKind::InvalidArgument, "Rectangle out of bounds"))?;
        for row in sub.rows_mut() {
            row.as_chunks_mut::<4>().0.fill(px);
        }
        Ok(())
    }

    pub fn set_alpha_to_255(&mut self) -> Result<(), FlowError> {
        for row in self.rows_mut() {
            debug_assert!(row.len().is_multiple_of(4), "RGBA row length must be a multiple of 4");
            garb::bytes::fill_alpha_rgba(row).unwrap();
        }
        Ok(())
    }

    pub fn normalize_unused_alpha(&mut self) -> Result<(), FlowError> {
        if self.alpha_meaningful() {
            return Ok(());
        }
        self.set_alpha_to_255()
    }

    pub fn apply_matte(&mut self, matte: imageflow_types::Color) -> Result<(), FlowError> {
        if self.pixel_layout() != PixelLayout::RGBA {
            return Err(nerror!(ErrorKind::InvalidState, "Cannot apply matte to non-RGBA bitmap"));
        }
        if self.alpha_meaningful() {
            let matte_rgba =
                matte.to_color_32().map_err(|e| FlowError::from(e).track())?.to_rgba8();
            for row in self.rows_mut() {
                apply_matte_rgba8_slice(row, matte_rgba);
            }
            if matte.is_opaque() {
                self.set_alpha_meaningful(false);
            }
        }
        Ok(())
    }

    pub fn check_dimensions<T>(w: usize, h: usize) -> Result<(), FlowError> {
        if w == 0 || h == 0 {
            return Err(nerror!(ErrorKind::InvalidArgument, "Bitmap dimensions cannot be zero"));
        }
        if w.saturating_mul(std::mem::size_of::<T>()) >= i32::MAX as usize / h {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Bitmap dimensions cannot be so large they would cause i32 overflow"
            ));
        }
        Ok(())
    }

    pub fn create_u8(
        w: u32,
        h: u32,
        pixel_layout: PixelLayout,
        alpha_meaningful: bool,
        compositing_mode: BitmapCompositing,
    ) -> Result<Bitmap, FlowError> {
        if w == 0 || h == 0 {
            return Err(nerror!(ErrorKind::InvalidArgument, "Bitmap dimensions cannot be zero"));
        }
        if w > i32::MAX as u32 || h > i32::MAX as u32 {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Bitmap dimensions {}x{} would cause i32 overflow (max i32 is {})",
                w,
                h,
                i32::MAX
            ));
        }
        let t_per_pixel = pixel_layout.channels();
        let zen_fmt = make_zen_pixel_format(pixel_layout, alpha_meaningful);
        let stride_bytes = zen_fmt
            .layout()
            .aligned_stride(w, RowAlign::Cache64)
            .map_err(|e| nerror!(ErrorKind::InvalidArgument, "Invalid bitmap dimensions: {}", e))?;
        if stride_bytes > i32::MAX as usize {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Bitmap stride {} would cause i32 overflow",
                stride_bytes
            ));
        }
        Bitmap::check_dimensions::<u8>(stride_bytes, h as usize).map_err(|e| e.track())?;

        let pixels = PixelBuf::new_raw_zeroed_aligned(w, h, zen_fmt, RowAlign::Cache64).map_err(
            |e| {
                let kind = match e.error() {
                    BufferError::AllocationFailed => ErrorKind::AllocationFailed,
                    _ => ErrorKind::InvalidArgument,
                };
                nerror!(
                    kind.clone(),
                    "Failed to allocate {}x{}x{} bitmap ({} bytes). Reduce dimensions or increase RAM: {}",
                    w,
                    h,
                    t_per_pixel,
                    h as usize * stride_bytes,
                    e
                )
            },
        )?;

        let mut b =
            Bitmap { pixels: Some(pixels), compose: compositing_mode.clone(), cropped: false };

        if let BitmapCompositing::BlendWithMatte(c) = compositing_mode
            && c != imageflow_types::Color::Transparent
        {
            b.fill_rect(0, 0, w, h, &c).map_err(|e| e.track())?;
        }
        Ok(b)
    }

    /// Adopt a decoded `zenpixels::PixelBuf` as an RGBA/RGBx `Bitmap`.
    ///
    /// When the buffer is single-slab, uniquely owned (`is_mutable_in_place`),
    /// 8-bit 4bpp with a 4-byte-aligned base pointer and stride within `i32`
    /// bounds, adopts it in place with zero allocation:
    /// - `Rgba` / `Rgbx` / `CmykInverted`: zero-copy relabel only.
    /// - `Cmyk`: in-place byte inversion + relabel.
    /// - `Bgra` / `Bgrx`: in-place swizzle + relabel.
    ///
    /// Otherwise allocates a fresh `Bitmap` and converts via `copy_pixel_view_to_bitmap`.
    pub(crate) fn from_decoded_pixel_buf(
        mut buf: PixelBuf,
        has_alpha: bool,
    ) -> Result<Bitmap, FlowError> {
        let w = buf.width();
        let h = buf.height();
        if w == 0 || h == 0 {
            return Err(nerror!(ErrorKind::InvalidArgument, "Bitmap dimensions cannot be zero"));
        }
        if w > i32::MAX as u32 || h > i32::MAX as u32 {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Bitmap dimensions {}x{} would cause i32 overflow (max i32 is {})",
                w,
                h,
                i32::MAX
            ));
        }

        let target_fmt =
            if has_alpha { ZenPixelFormat::RGBA8_SRGB } else { ZenPixelFormat::RGBX8_SRGB };
        let layout = buf.format().layout();
        let can_adopt_zero_copy = !buf.is_banded()
            && buf.is_mutable_in_place()
            && layout.sample() == SampleType::U8
            && layout.bytes_per_pixel() == 4
            && buf.as_strided().is_some_and(|(data, stride)| {
                stride.is_multiple_of(4)
                    && stride <= i32::MAX as usize
                    && (data.as_ptr() as usize).is_multiple_of(4)
                    && Bitmap::check_dimensions::<u8>(stride, h as usize).is_ok()
            });

        if can_adopt_zero_copy {
            match layout.order() {
                ChannelOrder::Rgba | ChannelOrder::Rgbx | ChannelOrder::CmykInverted => {
                    let relabeled = buf
                        .relabel_format(target_fmt)
                        .expect("4bpp U8 relabel preserves sample, packing, and bpp");
                    return Ok(Bitmap {
                        pixels: Some(relabeled),
                        compose: BitmapCompositing::ReplaceSelf,
                        cropped: false,
                    });
                }
                ChannelOrder::Cmyk => {
                    let (data, stride) =
                        buf.as_strided_mut().expect("verified single-slab mutable PixelBuf");
                    let row_bytes = w as usize * 4;
                    for y in 0..h as usize {
                        let start = y * stride;
                        for b in &mut data[start..start + row_bytes] {
                            *b = 255 - *b;
                        }
                    }
                    let relabeled = buf
                        .relabel_format(target_fmt)
                        .expect("4bpp U8 relabel preserves sample, packing, and bpp");
                    return Ok(Bitmap {
                        pixels: Some(relabeled),
                        compose: BitmapCompositing::ReplaceSelf,
                        cropped: false,
                    });
                }
                ChannelOrder::Bgra | ChannelOrder::Bgrx => {
                    let (data, stride) =
                        buf.as_strided_mut().expect("verified single-slab mutable PixelBuf");
                    garb::bytes::rgba_to_bgra_inplace_strided(data, w as usize, h as usize, stride)
                        .map_err(|e| {
                            nerror!(
                                ErrorKind::InvalidOperation,
                                "In-place BGRA->RGBA swizzle failed: {:?}",
                                e
                            )
                        })?;
                    let relabeled = buf
                        .relabel_format(target_fmt)
                        .expect("4bpp U8 relabel preserves sample, packing, and bpp");
                    return Ok(Bitmap {
                        pixels: Some(relabeled),
                        compose: BitmapCompositing::ReplaceSelf,
                        cropped: false,
                    });
                }
                _ => {}
            }
        }

        let mut bitmap =
            Bitmap::create_u8(w, h, PixelLayout::RGBA, has_alpha, BitmapCompositing::ReplaceSelf)?;
        let (dst, dst_stride) = bitmap.as_strided_mut();
        copy_pixel_view_to_bitmap(dst, dst_stride, &buf.as_view())?;
        Ok(bitmap)
    }

    /// Convert a borrowed decoded `zenpixels::PixelView` into an RGBA/RGBx `Bitmap`.
    #[cfg(feature = "tiff")]
    pub(crate) fn from_decoded_pixel_view(
        view: &PixelView<'_>,
        has_alpha: bool,
    ) -> Result<Bitmap, FlowError> {
        let w = view.width();
        let h = view.height();
        if w == 0 || h == 0 {
            return Err(nerror!(ErrorKind::InvalidArgument, "Bitmap dimensions cannot be zero"));
        }
        if w > i32::MAX as u32 || h > i32::MAX as u32 {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Bitmap dimensions {}x{} would cause i32 overflow (max i32 is {})",
                w,
                h,
                i32::MAX
            ));
        }
        let mut bitmap =
            Bitmap::create_u8(w, h, PixelLayout::RGBA, has_alpha, BitmapCompositing::ReplaceSelf)?;
        let (dst, dst_stride) = bitmap.as_strided_mut();
        copy_pixel_view_to_bitmap(dst, dst_stride, view)?;
        Ok(bitmap)
    }

    pub fn crop(&mut self, x1: u32, y1: u32, x2: u32, y2: u32) -> Result<(), FlowError> {
        let (w, h) = (self.w(), self.h());
        if x2 <= x1 || y2 <= y1 || x2 > w || y2 > h {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Invalid crop bounds {:?} (image {}x{})",
                ((x1, y1), (x2, y2)),
                w,
                h
            ));
        }

        let rect = PixelRect::new(x1, y1, x2 - x1, y2 - y1);
        let owned = self.pixels.take().expect("Bitmap pixel buffer missing");
        self.pixels = Some(owned.into_crop(rect).expect("pre-validated crop bounds"));
        self.cropped = true;
        Ok(())
    }
}

#[test]
fn test_fill_and_rows_for_1x1() {
    let mut c = BitmapsContainer::with_capacity(1);
    let b1 =
        c.create_bitmap_u8(1, 1, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf).unwrap();
    let mut bitmap = c.try_borrow_mut(b1).unwrap();
    bitmap.fill_rectangle(Color32(0xFF0000FF), 0, 0, 1, 1).unwrap();
    let mut row_count = 0;
    for row in bitmap.rows() {
        assert_eq!(row.len(), bitmap.w() as usize * bitmap.bytes_per_pixel());
        assert_eq!(row, &[0x00, 0x00, 0xFF, 0xFF]);
        row_count += 1;
    }
    assert_eq!(row_count, bitmap.h() as usize);
}

#[test]
fn test_fill_rectangle_and_rows_rgba32() {
    let mut c = BitmapsContainer::with_capacity(1);
    let b1 =
        c.create_bitmap_u8(5, 5, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf).unwrap();
    let mut bitmap = c.try_borrow_mut(b1).unwrap();
    for y in 0..bitmap.h() {
        for x in 0..bitmap.w() {
            let color = Color32::from_rgba(x as u8, y as u8, 0, 255);
            bitmap.fill_rectangle(color, x, y, x + 1, y + 1).unwrap();
        }
    }
    for (y, row) in bitmap.rows().enumerate() {
        assert_eq!(row.len(), bitmap.w() as usize * 4);
        for (x, px) in bytemuck::cast_slice::<u8, RGBA8>(row).iter().enumerate() {
            assert_eq!(*px, RGBA8::new(x as u8, y as u8, 0x00, 0xFF));
        }
    }
}

#[test]
fn test_pixelbuf_formats_u8_roundtrip() {
    for &(layout, alpha_meaningful) in &[
        (PixelLayout::RGBA, true),
        (PixelLayout::RGBA, false),
        (PixelLayout::RGB, false),
        (PixelLayout::Gray, false),
    ] {
        let b = Bitmap::create_u8(7, 5, layout, alpha_meaningful, BitmapCompositing::ReplaceSelf)
            .unwrap();
        assert_eq!((b.w(), b.h()), (7, 5));
        assert_eq!(b.pixel_layout(), layout);
        assert_eq!(b.alpha_meaningful(), alpha_meaningful);
        assert_eq!(b.bytes_per_pixel(), layout.channels());
    }
}

#[test]
fn test_resolve_draw_compositing() {
    let replace =
        Bitmap::create_u8(4, 4, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf).unwrap();
    assert_eq!(replace.resolve_draw_compositing(true), BitmapCompositing::BlendWithSelf);
    assert_eq!(replace.resolve_draw_compositing(false), BitmapCompositing::ReplaceSelf);

    let matte_rgba = Bitmap::create_u8(
        4,
        4,
        PixelLayout::RGBA,
        true,
        BitmapCompositing::BlendWithMatte(imageflow_types::Color::Black),
    )
    .unwrap();
    assert_eq!(
        matte_rgba.resolve_draw_compositing(true),
        BitmapCompositing::BlendWithMatte(imageflow_types::Color::Black)
    );
    assert_eq!(matte_rgba.resolve_draw_compositing(false), BitmapCompositing::ReplaceSelf);

    let matte_rgbx = Bitmap::create_u8(
        4,
        4,
        PixelLayout::RGBA,
        false,
        BitmapCompositing::BlendWithMatte(imageflow_types::Color::Black),
    )
    .unwrap();
    assert_eq!(
        matte_rgbx.resolve_draw_compositing(false),
        BitmapCompositing::BlendWithMatte(imageflow_types::Color::Black)
    );
}

#[test]
fn test_crop_is_zero_copy_and_validates_bounds() {
    let mut b =
        Bitmap::create_u8(8, 6, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf).unwrap();
    for y in 0..6u32 {
        let row = b.row_mut(y).unwrap();
        for x in 0..8u32 {
            row[x as usize * 4..x as usize * 4 + 4].copy_from_slice(&[x as u8, y as u8, 42, 255]);
        }
    }
    let (orig_ptr, orig_stride) = {
        let (s, stride) = b.as_strided();
        (s.as_ptr(), stride)
    };

    // Invalid bounds must error without corrupting the bitmap.
    assert!(b.crop(5, 0, 5, 4).is_err());
    assert!(b.crop(0, 0, 9, 6).is_err());
    assert!(!b.is_cropped());
    assert_eq!((b.w(), b.h()), (8, 6));

    b.crop(2, 1, 6, 4).unwrap();
    assert!(b.is_cropped());
    assert_eq!((b.w(), b.h()), (4, 3));
    let (cropped_ptr, cropped_stride) = {
        let (s, stride) = b.as_strided();
        (s.as_ptr(), stride)
    };
    assert_eq!(cropped_stride, orig_stride);
    assert_eq!(cropped_ptr as usize, orig_ptr as usize + orig_stride + 2 * 4);
    assert_eq!(b.get_pixel_rgba8(0, 0), Some(RGBA8::new(2, 1, 42, 255)));
    assert_eq!(b.get_pixel_rgba8(3, 2), Some(RGBA8::new(5, 3, 42, 255)));
}

#[test]
fn test_set_alpha_meaningful_relabels_in_place() {
    let mut b =
        Bitmap::create_u8(4, 4, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf).unwrap();
    let ptr_before = b.as_strided().0.as_ptr();
    assert!(b.alpha_meaningful());
    assert_eq!(b.pixel_buf().format(), &ZenPixelFormat::RGBA8_SRGB);

    b.set_alpha_meaningful(false);
    assert!(!b.alpha_meaningful());
    assert_eq!(b.pixel_buf().format(), &ZenPixelFormat::RGBX8_SRGB);
    assert_eq!(b.as_strided().0.as_ptr(), ptr_before);

    b.set_alpha_meaningful(true);
    assert!(b.alpha_meaningful());
    assert_eq!(b.pixel_buf().format(), &ZenPixelFormat::RGBA8_SRGB);
    assert_eq!(b.as_strided().0.as_ptr(), ptr_before);
}

#[test]
fn test_from_decoded_pixel_buf_zero_copy_and_fallbacks() {
    // 1. RGBA8 -> zero-copy (exact same backing pointer)
    let mut rgba_buf =
        PixelBuf::new_raw_zeroed_aligned(4, 3, ZenPixelFormat::RGBA8_SRGB, RowAlign::Cache64)
            .unwrap();
    rgba_buf.as_strided_mut().unwrap().0[..4].copy_from_slice(&[10, 20, 30, 40]);
    let orig_ptr = rgba_buf.as_strided().unwrap().0.as_ptr();
    let bm = Bitmap::from_decoded_pixel_buf(rgba_buf, true).unwrap();
    assert_eq!(bm.as_strided().0.as_ptr(), orig_ptr);
    assert!(bm.alpha_meaningful());
    assert_eq!(bm.get_pixel_rgba8(0, 0), Some(RGBA8::new(10, 20, 30, 40)));

    // 2. RGBX8 -> zero-copy with alpha_meaningful=false
    let rgbx_buf =
        PixelBuf::new_raw_zeroed_aligned(4, 3, ZenPixelFormat::RGBX8_SRGB, RowAlign::Cache64)
            .unwrap();
    let orig_ptr = rgbx_buf.as_strided().unwrap().0.as_ptr();
    let bm = Bitmap::from_decoded_pixel_buf(rgbx_buf, false).unwrap();
    assert_eq!(bm.as_strided().0.as_ptr(), orig_ptr);
    assert!(!bm.alpha_meaningful());

    // 3. CMYK8_INVERTED -> zero-copy passthrough
    let cmyk_inv_fmt = ZenPixelFormat::new(
        SampleLayout::CMYK8_INVERTED,
        ZenColorSpace::cmyk(true, AlphaMode::None, None),
    )
    .unwrap();
    let mut cmyk_inv_buf =
        PixelBuf::new_raw_zeroed_aligned(2, 2, cmyk_inv_fmt, RowAlign::Cache64).unwrap();
    cmyk_inv_buf.as_strided_mut().unwrap().0[..4].copy_from_slice(&[1, 2, 3, 4]);
    let orig_ptr = cmyk_inv_buf.as_strided().unwrap().0.as_ptr();
    let bm = Bitmap::from_decoded_pixel_buf(cmyk_inv_buf, false).unwrap();
    assert_eq!(bm.as_strided().0.as_ptr(), orig_ptr);
    assert_eq!(bm.get_pixel_rgba8(0, 0), Some(RGBA8::new(1, 2, 3, 4)));

    // 4. CMYK8 -> in-place inversion (same pointer, bytes inverted)
    let cmyk_fmt = ZenPixelFormat::cmyk8(None).unwrap();
    let mut cmyk_buf = PixelBuf::new_raw_zeroed_aligned(2, 2, cmyk_fmt, RowAlign::Cache64).unwrap();
    cmyk_buf.as_strided_mut().unwrap().0[..4].copy_from_slice(&[10, 20, 30, 40]);
    let orig_ptr = cmyk_buf.as_strided().unwrap().0.as_ptr();
    let bm = Bitmap::from_decoded_pixel_buf(cmyk_buf, false).unwrap();
    assert_eq!(bm.as_strided().0.as_ptr(), orig_ptr);
    assert_eq!(bm.get_pixel_rgba8(0, 0), Some(RGBA8::new(245, 235, 225, 215)));

    // 5. BGRA8 -> in-place swizzle (same pointer, B<->R swapped)
    let bgra_fmt = ZenPixelFormat::new(SampleLayout::BGRA8, ZenColorSpace::SRGB_ALPHA).unwrap();
    let mut bgra_buf = PixelBuf::new_raw_zeroed_aligned(2, 2, bgra_fmt, RowAlign::Cache64).unwrap();
    bgra_buf.as_strided_mut().unwrap().0[..4].copy_from_slice(&[30, 20, 10, 200]);
    let orig_ptr = bgra_buf.as_strided().unwrap().0.as_ptr();
    let bm = Bitmap::from_decoded_pixel_buf(bgra_buf, true).unwrap();
    assert_eq!(bm.as_strided().0.as_ptr(), orig_ptr);
    assert_eq!(bm.get_pixel_rgba8(0, 0), Some(RGBA8::new(10, 20, 30, 200)));

    // 6. RGB8 -> fallback expansion to RGBA with alpha=255
    let mut rgb_buf =
        PixelBuf::new_raw_zeroed_aligned(2, 1, ZenPixelFormat::RGB8_SRGB, RowAlign::Cache64)
            .unwrap();
    rgb_buf.as_strided_mut().unwrap().0[..6].copy_from_slice(&[11, 22, 33, 44, 55, 66]);
    let bm = Bitmap::from_decoded_pixel_buf(rgb_buf, false).unwrap();
    assert_eq!(bm.get_pixel_rgba8(0, 0), Some(RGBA8::new(11, 22, 33, 255)));
    assert_eq!(bm.get_pixel_rgba8(1, 0), Some(RGBA8::new(44, 55, 66, 255)));

    // 7. GRAY8 -> fallback expansion to RGBA
    let mut gray_buf =
        PixelBuf::new_raw_zeroed_aligned(2, 1, ZenPixelFormat::GRAY8_SRGB, RowAlign::Cache64)
            .unwrap();
    gray_buf.as_strided_mut().unwrap().0[..2].copy_from_slice(&[77, 188]);
    let bm = Bitmap::from_decoded_pixel_buf(gray_buf, false).unwrap();
    assert_eq!(bm.get_pixel_rgba8(0, 0), Some(RGBA8::new(77, 77, 77, 255)));
    assert_eq!(bm.get_pixel_rgba8(1, 0), Some(RGBA8::new(188, 188, 188, 255)));
}

#[test]
fn test_dimension_validation_errors() {
    let err = Bitmap::create_u8(0, 10, PixelLayout::RGBA, true, BitmapCompositing::ReplaceSelf)
        .err()
        .unwrap();
    assert_eq!(err.kind, ErrorKind::InvalidArgument);

    let err = Bitmap::create_u8(
        i32::MAX as u32 + 1,
        1,
        PixelLayout::RGBA,
        true,
        BitmapCompositing::ReplaceSelf,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind, ErrorKind::InvalidArgument);

    let err = Bitmap::create_u8(
        100_000,
        100_000,
        PixelLayout::RGBA,
        true,
        BitmapCompositing::ReplaceSelf,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind, ErrorKind::InvalidArgument);
}
