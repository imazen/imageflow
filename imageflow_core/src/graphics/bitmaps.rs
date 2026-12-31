use crate::ffi::PixelFormat;
use crate::{ErrorKind, FlowError};
use bytemuck::Pod;
#[cfg(test)]
use imageflow_helpers::colors::Color32;
use rgb::RGBA8;
use slotmap::*;
use std::cell::{RefCell, RefMut};
use std::fmt;
use zenpixels::{
    AlphaMode, BufferError, ChannelOrder, ColorSpace as ZenColorSpace, PixelBuf,
    PixelFormat as ZenPixelFormat, PixelRect, PixelView, RowAlign, SampleLayout, SampleType,
    Transfer,
};

new_key_type! {
    pub struct BitmapKey;
}

pub struct BitmapsContainer {
    map: ::slotmap::DenseSlotMap<BitmapKey, RefCell<Bitmap>>,
}

// impl Drop for BitmapsContainer {
//     fn drop(&mut self) {
//         eprintln!("Dropping BitmapsContainer with {} bitmaps", self.map.len());
//     }
// }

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

    pub fn try_borrow_mut(&self, key: BitmapKey) -> Result<RefMut<'_, Bitmap>, FlowError> {
        let lookup = self.get(key);
        if lookup.is_none() {
            // collect all the slotmap keys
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
        lookup.unwrap().try_borrow_mut().map_err(|e| nerror!(ErrorKind::FailedBorrow))
    }

    pub fn free(&mut self, key: BitmapKey) -> bool {
        // eprintln!("Freeing {:?} from slotmap {:p}", key, &self.map);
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

    pub fn create_bitmap_f32(
        &mut self,
        w: u32,
        h: u32,
        pixel_layout: PixelLayout,
        alpha_premultiplied: bool,
        alpha_meaningful: bool,
        color_space: ColorSpace,
    ) -> Result<BitmapKey, FlowError> {
        let key = self.map.insert(RefCell::new(Bitmap::create_float(
            w,
            h,
            pixel_layout,
            alpha_premultiplied,
            alpha_meaningful,
            color_space,
        )?));
        // eprintln!("Creating bitmap {:?} in slotmap {:p}", key, &self.map);
        Ok(key)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_bitmap_u8(
        &mut self,
        w: u32,
        h: u32,
        pixel_layout: PixelLayout,
        alpha_premultiplied: bool,
        alpha_meaningful: bool,
        color_space: ColorSpace,
        compose: BitmapCompositing,
    ) -> Result<BitmapKey, FlowError> {
        let key = self.map.insert(RefCell::new(Bitmap::create_u8(
            w,
            h,
            pixel_layout,
            alpha_premultiplied,
            alpha_meaningful,
            color_space,
            compose,
        )?));
        // eprintln!("Creating bitmap {:?} in slotmap {:p}", key, &self.map);
        Ok(key)
    }
}

#[test]
fn crop_bitmap() {
    let mut c = BitmapsContainer::with_capacity(2);
    let b1 =
        c.create_bitmap_f32(10, 10, PixelLayout::RGBA, false, true, ColorSpace::LinearRGB).unwrap();
    let b2 = c
        .create_bitmap_u8(
            10,
            10,
            PixelLayout::RGBA,
            false,
            true,
            ColorSpace::StandardRGB,
            BitmapCompositing::ReplaceSelf,
        )
        .unwrap();

    let mut bitmap = c.get(b1).unwrap().borrow_mut();
    let mut full_window = bitmap.get_window_f32().unwrap();
    let mut window = full_window.window(1, 1, 6, 6).unwrap();
    window.slice_mut()[0] = 3f32;

    bitmap.set_alpha_meaningful(false);

    let _ = c.get(b1).unwrap();
    let _ = c.get(b2).unwrap();
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ColorSpace {
    StandardRGB,
    LinearRGB,
}

#[derive(Clone, Debug, PartialEq)]
pub enum BitmapCompositing {
    ReplaceSelf,
    BlendWithSelf,
    BlendWithMatte(imageflow_types::Color),
}
pub use imageflow_types::PixelLayout;

pub struct BitmapWindowMut<'a, T> {
    slice: &'a mut [T],
    info: BitmapInfo,
    is_sub_window: bool,
}

// impl debug for Bitmap
impl<'a, T> fmt::Debug for BitmapWindowMut<'a, T>
where
    T: Pod,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let type_name = std::any::type_name::<T>();

        write!(
            f,
            "BitmapWindowMut<{}> {{ slice: {} w: {}, h: {}, t_per_pixel: {}, info: {:?} }}",
            type_name,
            self.slice.len(),
            self.w(),
            self.h(),
            self.t_per_pixel(),
            self.info
        )
    }
}

impl<'a, T> BitmapWindowMut<'a, T>
where
    T: Pod,
{
    pub fn get_pixel(&self, x: u32, y: u32) -> Option<&[T]> {
        let t_per_pixel = self.t_per_pixel();
        let index = (y * self.info.t_stride + x * t_per_pixel as u32) as usize;
        self.slice.get(index..index + t_per_pixel)
    }

    #[inline]
    pub fn size_16(&self) -> Result<(u16, u16), FlowError> {
        let w = self.w();
        let h = self.h();
        if h > u16::MAX as u32 || w > u16::MAX as u32 {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Bitmap size {}x{} is too large to fit in a u16",
                w,
                h
            ));
        }
        Ok((w as u16, h as u16))
    }

    #[inline]
    pub fn size(&self) -> (u32, u32) {
        (self.w(), self.h())
    }
    #[inline]
    pub fn size_usize(&self) -> (usize, usize) {
        (self.w() as usize, self.h() as usize)
    }
    #[inline]
    pub fn size_i32(&self) -> (i32, i32) {
        if (self.w() > i32::MAX as u32) || (self.h() > i32::MAX as u32) {
            panic!("Bitmap size {}x{} is too large to fit in a i32", self.w(), self.h());
        }
        (self.w() as i32, self.h() as i32)
    }
    #[inline]
    pub fn is_cropped(&self) -> bool {
        self.is_sub_window
    }

    #[inline]
    pub fn t_stride(&self) -> usize {
        self.info.t_stride as usize
    }

    /// Does not mean this is u8 instead of f32
    #[inline]
    pub fn pixel_format(&self) -> PixelFormat {
        self.info.calculate_pixel_format().unwrap()
    }

    pub fn stride_padding(&self) -> usize {
        self.info.t_stride as usize - self.info.w as usize * self.t_per_pixel()
    }

    #[inline]
    pub fn w(&self) -> u32 {
        self.info.width()
    }
    #[inline]
    pub fn h(&self) -> u32 {
        self.info.height()
    }
    #[inline]
    pub fn w_i32(&self) -> i32 {
        if self.w() > i32::MAX as u32 {
            panic!("Bitmap width {} is too large to fit in a i32", self.w());
        }
        self.w() as i32
    }
    #[inline]
    pub fn h_i32(&self) -> i32 {
        if self.h() > i32::MAX as u32 {
            panic!("Bitmap height {} is too large to fit in a i32", self.h());
        }
        self.h() as i32
    }

    #[inline]
    pub fn t_per_pixel(&self) -> usize {
        self.info.t_per_pixel()
    }

    pub fn row_mut(&mut self, index: usize) -> Option<&mut [T]> {
        if index >= self.info.h as usize {
            None
        } else {
            let start_index = (self.info.t_stride as usize).checked_mul(index).unwrap();
            let end_index = start_index + self.info.w as usize * self.t_per_pixel();
            Some(&mut self.slice[start_index..end_index])
        }
    }
    pub fn row(&self, index: usize) -> Option<&[T]> {
        if index >= self.info.h as usize {
            None
        } else {
            let start_index = (self.info.t_stride as usize).checked_mul(index).unwrap();
            let end_index = start_index + self.info.w as usize * self.t_per_pixel();
            Some(&self.slice[start_index..end_index])
        }
    }

    pub fn row_window(&mut self, index: u32) -> Option<BitmapWindowMut<'_, T>> {
        let w = self.w();
        self.window(0, index, w, index + 1)
    }

    pub fn slice_mut(&mut self) -> &mut [T] {
        //Exclude padding/alignment/stride after last pixel
        let last_pixel_offset =
            self.info.t_stride() * (self.info.h - 1) + self.info.w * self.t_per_pixel() as u32;
        self.slice[0..last_pixel_offset as usize].as_mut()
    }
    pub fn get_slice(&self) -> &[T] {
        //Exclude padding/alignment/stride after last pixel
        let last_pixel_offset =
            self.info.t_stride() * (self.info.h - 1) + self.info.w * self.t_per_pixel() as u32;
        self.slice[0..last_pixel_offset as usize].as_ref()
    }
    pub fn underlying_slice(&self) -> &[T] {
        self.slice
    }

    pub fn info(&self) -> &BitmapInfo {
        &self.info
    }

    pub fn window(&mut self, x1: u32, y1: u32, x2: u32, y2: u32) -> Option<BitmapWindowMut<'_, T>> {
        if x1 >= x2 || y1 >= y2 || x2 > self.info.width() || y2 > self.info.height() {
            return None; // Err(nerror!(ErrorKind::InvalidArgument, "x1,y1,x2,y2 must be within window bounds"));
        }
        let t_per_pixel = self.t_per_pixel();
        let offset = (x1 * t_per_pixel as u32) + (y1 * self.info.t_stride());
        let (orig_w, orig_h) = (self.w(), self.h());
        Some(BitmapWindowMut {
            slice: &mut self.slice[offset as usize..],
            info: BitmapInfo {
                w: x2 - x1,
                h: y2 - y1,
                t_stride: self.info.t_stride(),
                info: self.info.info.clone(),
                t_per_pixel: t_per_pixel as u32,
            },
            is_sub_window: (x1, y1, x2, y2) != (0, 0, orig_w, orig_h),
        })
    }

    // Split the window into two separate non-overlapping windows at the given y coordinate
    pub fn split_off(&mut self, y: u32) -> Option<BitmapWindowMut<'a, T>> {
        if y >= self.h() {
            return None;
        }
        // create 2 new BitmapInfo, but with different h values
        let mut info2 = self.info.clone();
        info2.h = self.h() - y;

        let s = std::mem::take(&mut self.slice);

        let (top, bottom) = s.split_at_mut(y as usize * self.info.t_stride as usize);
        self.slice = top;
        self.info.h = y;
        Some(BitmapWindowMut { slice: bottom, info: info2, is_sub_window: true })
    }
}

impl Bitmap {
    pub fn get_window_u8(&mut self) -> Option<BitmapWindowMut<'_, u8>> {
        let info = self.info();
        self.get_u8_slice().map(|slice| BitmapWindowMut { slice, info, is_sub_window: false })
    }
    pub fn get_window_rgba32(&mut self) -> Option<BitmapWindowMut<'_, rgb::RGBA8>> {
        let mut info = self.info();
        if !info.t_stride.is_multiple_of(4) {
            return None;
        }
        info.t_stride /= 4;
        info.t_per_pixel = 1;

        self.get_rgba32_slice().map(|slice| BitmapWindowMut { slice, info, is_sub_window: false })
    }

    pub fn get_window_rgba_f32(&mut self) -> Option<BitmapWindowMut<'_, rgb::Rgba<f32>>> {
        let mut info = self.info();
        if !info.t_stride.is_multiple_of(4) {
            return None;
        }
        info.t_stride /= 4;
        info.t_per_pixel = 1;

        self.get_rgba_f32_slice().map(|slice| BitmapWindowMut { slice, info, is_sub_window: false })
    }
    pub fn get_window_f32(&mut self) -> Option<BitmapWindowMut<'_, f32>> {
        let info = self.info();
        self.get_f32_slice().map(|slice| BitmapWindowMut { slice, info, is_sub_window: false })
    }

    fn get_u8_slice(&mut self) -> Option<&mut [u8]> {
        let buf = self.pixel_buf_mut();
        if buf.format().layout().sample() != SampleType::U8 {
            return None;
        }
        buf.as_strided_mut().map(|(slice, _)| slice)
    }
    fn get_rgba32_slice(&mut self) -> Option<&mut [rgb::RGBA8]> {
        let buf = self.pixel_buf_mut();
        let layout = buf.format().layout();
        if layout.sample() != SampleType::U8 || layout.channels() != 4 {
            return None;
        }
        let (slice, _) = buf.as_strided_mut()?;
        bytemuck::try_cast_slice_mut::<u8, rgb::RGBA8>(slice).ok()
    }
    fn get_f32_slice(&mut self) -> Option<&mut [f32]> {
        let buf = self.pixel_buf_mut();
        if buf.format().layout().sample() != SampleType::F32 {
            return None;
        }
        let (slice, _) = buf.as_strided_mut()?;
        bytemuck::try_cast_slice_mut::<u8, f32>(slice).ok()
    }
    fn get_rgba_f32_slice(&mut self) -> Option<&mut [rgb::Rgba<f32>]> {
        let buf = self.pixel_buf_mut();
        let layout = buf.format().layout();
        if layout.sample() != SampleType::F32 || layout.channels() != 4 {
            return None;
        }
        let (slice, _) = buf.as_strided_mut()?;
        bytemuck::try_cast_slice_mut::<u8, rgb::Rgba<f32>>(slice).ok()
    }

    pub fn apply_matte(&mut self, matte: imageflow_types::Color) -> Result<(), FlowError> {
        let info = self.info();
        if info.pixel_layout() != PixelLayout::RGBA {
            return Err(nerror!(ErrorKind::InvalidState, "Cannot apply matte to non-RGBA bitmap"));
        }
        if info.alpha_meaningful() {
            let mut window = self.get_window_rgba32().unwrap();
            crate::graphics::blend::apply_matte(&mut window, matte.clone())
                .map_err(|e| e.at(here!()))?;
            if matte.is_opaque() {
                self.set_alpha_meaningful(false);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct SurfaceInfo {
    alpha_premultiplied: bool,
    alpha_meaningful: bool,
    color_space: ColorSpace,
    pixel_layout: PixelLayout,
    compose: BitmapCompositing,
}

impl SurfaceInfo {
    pub fn alpha_premultiplied(&self) -> bool {
        self.alpha_premultiplied
    }
    #[inline]
    pub fn pixel_layout(&self) -> PixelLayout {
        self.pixel_layout
    }
    #[inline]
    pub fn color_space(&self) -> ColorSpace {
        self.color_space
    }

    #[inline]
    pub fn alpha_meaningful(&self) -> bool {
        self.alpha_meaningful
    }
    #[inline]
    pub fn compose(&self) -> &BitmapCompositing {
        &self.compose
    }
    pub(crate) fn calculate_pixel_format(&self) -> Result<PixelFormat, FlowError> {
        Ok(match self.pixel_layout() {
            PixelLayout::RGB => PixelFormat::Bgr24,
            PixelLayout::RGBA if self.alpha_meaningful() => PixelFormat::Bgra32,
            PixelLayout::RGBA if !self.alpha_meaningful() => PixelFormat::Bgr32,
            PixelLayout::Gray => PixelFormat::Gray8,
            _ => {
                return Err(nerror!(ErrorKind::InvalidState));
            }
        })
    }
}

#[derive(Clone, Debug)]
pub struct BitmapInfo {
    w: u32,
    h: u32,
    /// Row stride
    t_stride: u32,
    t_per_pixel: u32,
    info: SurfaceInfo,
}

impl BitmapInfo {
    pub fn calculate_pixel_format(&self) -> Result<PixelFormat, FlowError> {
        self.info.calculate_pixel_format()
    }
}

impl BitmapInfo {
    #[inline]
    pub fn width(&self) -> u32 {
        self.w
    }
    #[inline]
    pub fn height(&self) -> u32 {
        self.h
    }

    pub fn surface_info(&self) -> &SurfaceInfo {
        &self.info
    }

    /// Row stride
    #[inline]
    pub fn t_stride(&self) -> u32 {
        self.t_stride
    }

    #[inline]
    pub fn t_per_pixel(&self) -> usize {
        self.t_per_pixel as usize
    }
    #[inline]
    pub fn pixel_layout(&self) -> PixelLayout {
        self.info.pixel_layout
    }
    #[inline]
    pub fn color_space(&self) -> ColorSpace {
        self.info.color_space
    }

    #[inline]
    pub fn alpha_premultiplied(&self) -> bool {
        self.info.alpha_premultiplied
    }
    #[inline]
    pub fn alpha_meaningful(&self) -> bool {
        self.info.alpha_meaningful
    }
    #[inline]
    pub fn compose(&self) -> &BitmapCompositing {
        &self.info.compose
    }
}
fn make_zen_pixel_format(
    sample: SampleType,
    pixel_layout: PixelLayout,
    alpha_premultiplied: bool,
    alpha_meaningful: bool,
    color_space: ColorSpace,
) -> ZenPixelFormat {
    let (order, zen_color) = match pixel_layout {
        PixelLayout::RGBA if alpha_meaningful => {
            let alpha =
                if alpha_premultiplied { AlphaMode::Premultiplied } else { AlphaMode::Straight };
            let base = match color_space {
                ColorSpace::StandardRGB => ZenColorSpace::SRGB,
                ColorSpace::LinearRGB => ZenColorSpace::LINEAR_SRGB,
            };
            (ChannelOrder::Rgba, base.with_alpha(alpha))
        }
        PixelLayout::RGBA => {
            let base = match color_space {
                ColorSpace::StandardRGB => ZenColorSpace::SRGB,
                ColorSpace::LinearRGB => ZenColorSpace::LINEAR_SRGB,
            };
            (ChannelOrder::Rgbx, base.with_alpha(AlphaMode::Undefined))
        }
        PixelLayout::RGB => {
            let base = match color_space {
                ColorSpace::StandardRGB => ZenColorSpace::SRGB,
                ColorSpace::LinearRGB => ZenColorSpace::LINEAR_SRGB,
            };
            (ChannelOrder::Rgb, base)
        }
        PixelLayout::Gray => {
            let base = match color_space {
                ColorSpace::StandardRGB => ZenColorSpace::GRAY_SRGB,
                ColorSpace::LinearRGB => ZenColorSpace::GRAY_LINEAR,
            };
            (ChannelOrder::Gray, base)
        }
    };
    let layout = SampleLayout::new(sample, order);
    ZenPixelFormat::new(layout, zen_color).expect("validated imageflow bitmap format")
}

fn from_zen_pixel_format(fmt: &ZenPixelFormat) -> (PixelLayout, ColorSpace, bool, bool) {
    let color_space = match fmt.color() {
        ZenColorSpace::Rgb { transfer: Transfer::Linear, .. }
        | ZenColorSpace::Gray { transfer: Transfer::Linear, .. } => ColorSpace::LinearRGB,
        _ => ColorSpace::StandardRGB,
    };
    match fmt.layout().order() {
        ChannelOrder::Rgba => (
            PixelLayout::RGBA,
            color_space,
            true,
            matches!(fmt.color().alpha(), AlphaMode::Premultiplied),
        ),
        ChannelOrder::Rgbx => (PixelLayout::RGBA, color_space, false, false),
        ChannelOrder::Rgb => (PixelLayout::RGB, color_space, false, false),
        ChannelOrder::Gray => (PixelLayout::Gray, color_space, false, false),
        other => unreachable!("unsupported Bitmap ChannelOrder {:?}", other),
    }
}

/// Convert one row of arbitrary U8 pixels into packed 4bpp RGBA.
#[inline]
pub(crate) fn row_to_rgba(
    dst: &mut [u8],
    src: &[u8],
    width: usize,
    order: ChannelOrder,
    channels: usize,
) {
    match (channels, order) {
        (4, ChannelOrder::Bgra | ChannelOrder::Bgrx) => {
            garb::bytes::rgba_to_bgra(&src[..width * 4], &mut dst[..width * 4]).unwrap();
        }
        (4, _) => {
            dst[..width * 4].copy_from_slice(&src[..width * 4]);
        }
        (3, ChannelOrder::Bgr) => {
            // `rgb_to_bgra` swaps bytes 0 and 2 and appends alpha 255, which is
            // symmetric and converts BGR -> RGBA in one pass.
            garb::bytes::rgb_to_bgra(&src[..width * 3], &mut dst[..width * 4]).unwrap();
        }
        (3, _) => {
            garb::bytes::rgb_to_rgba(&src[..width * 3], &mut dst[..width * 4]).unwrap();
        }
        (2, _) => {
            garb::bytes::gray_alpha_to_rgba(&src[..width * 2], &mut dst[..width * 4]).unwrap();
        }
        (1, _) => {
            garb::bytes::gray_to_rgba(&src[..width], &mut dst[..width * 4]).unwrap();
        }
        _ => {
            for x in 0..width {
                let si = x * channels;
                let di = x * 4;
                if channels >= 4 {
                    dst[di] = src[si];
                    dst[di + 1] = src[si + 1];
                    dst[di + 2] = src[si + 2];
                    dst[di + 3] = src[si + 3];
                } else {
                    let v = src[si];
                    dst[di] = v;
                    dst[di + 1] = v;
                    dst[di + 2] = v;
                    dst[di + 3] = 255;
                }
            }
        }
    }
}

/// Copy decoded pixels from a `PixelView` into a strided 4bpp RGBA destination buffer.
fn copy_pixel_view_to_bitmap(dst: &mut [u8], dst_stride: usize, ps: &PixelView<'_>) {
    let w = ps.width();
    let h = ps.height();
    let layout = ps.format().layout();

    let is_u8 = layout.sample() == SampleType::U8;
    let is_rgba = is_u8 && matches!(layout.order(), ChannelOrder::Rgba | ChannelOrder::Rgbx);
    let is_bgra = is_u8 && matches!(layout.order(), ChannelOrder::Bgra | ChannelOrder::Bgrx);
    // Inverted CMYK (Adobe/libjpeg convention): pass through bytes verbatim into
    // the 4bpp bitmap slot — the downstream CMS stage (SourceProfile::CmykIcc,
    // using lcms TYPE_CMYK_8_REV) interprets the inverted CMYK bytes directly.
    let is_cmyk_inverted = is_u8 && layout.order() == ChannelOrder::CmykInverted;
    let is_cmyk = is_u8 && layout.order() == ChannelOrder::Cmyk;

    let row_bytes = w as usize * 4;

    if is_rgba || is_cmyk_inverted {
        for y in 0..h {
            let src_row = ps.row(y);
            let dst_start = y as usize * dst_stride;
            dst[dst_start..dst_start + row_bytes].copy_from_slice(&src_row[..row_bytes]);
        }
    } else if is_cmyk {
        // Non-inverted CMYK -> invert to match Adobe/libjpeg convention expected by CmykIcc.
        for y in 0..h {
            let src_row = ps.row(y);
            let dst_start = y as usize * dst_stride;
            for (d, &s) in
                dst[dst_start..dst_start + row_bytes].iter_mut().zip(&src_row[..row_bytes])
            {
                *d = 255 - s;
            }
        }
    } else if is_bgra {
        for y in 0..h {
            let src_row = ps.row(y);
            let dst_start = y as usize * dst_stride;
            garb::bytes::rgba_to_bgra(
                &src_row[..row_bytes],
                &mut dst[dst_start..dst_start + row_bytes],
            )
            .unwrap();
        }
    } else {
        let channels = layout.channels();
        let order = layout.order();
        for y in 0..h {
            let src_row = ps.row(y);
            let dst_start = y as usize * dst_stride;
            row_to_rgba(
                &mut dst[dst_start..dst_start + w as usize * 4],
                src_row,
                w as usize,
                order,
                channels,
            );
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
    pub fn compose(&self) -> &BitmapCompositing {
        &self.compose
    }
    #[inline]
    pub fn info(&self) -> BitmapInfo {
        let buf = self.pixel_buf();
        let (_, stride_bytes) = buf.as_strided().expect("Bitmap PixelBuf is always single-slab");
        let layout = buf.format().layout();
        let elem_size = match layout.sample() {
            SampleType::U8 => 1usize,
            SampleType::F32 => 4usize,
            other => unreachable!("unsupported Bitmap SampleType {:?}", other),
        };
        let (pixel_layout, color_space, alpha_meaningful, alpha_premultiplied) =
            from_zen_pixel_format(buf.format());
        BitmapInfo {
            w: buf.width(),
            h: buf.height(),
            t_stride: (stride_bytes / elem_size) as u32,
            t_per_pixel: layout.channels() as u32,
            info: SurfaceInfo {
                alpha_premultiplied,
                alpha_meaningful,
                color_space,
                pixel_layout,
                compose: self.compose.clone(),
            },
        }
    }
    #[inline]
    pub fn size(&self) -> (usize, usize) {
        (self.w() as usize, self.h() as usize)
    }
    #[inline]
    pub fn set_alpha_meaningful(&mut self, value: bool) {
        let buf = self.pixel_buf();
        let (pixel_layout, color_space, current_alpha, _) = from_zen_pixel_format(buf.format());
        if pixel_layout != PixelLayout::RGBA || current_alpha == value {
            return;
        }
        let sample = buf.format().layout().sample();
        let new_fmt = make_zen_pixel_format(sample, PixelLayout::RGBA, false, value, color_space);
        let owned = self.pixels.take().expect("Bitmap pixel buffer missing");
        self.pixels = Some(
            owned
                .relabel_format(new_fmt)
                .expect("RGBA <-> RGBX relabel preserves sample, packing, and bpp"),
        );
    }
    #[inline]
    pub fn set_compositing(&mut self, value: BitmapCompositing) {
        self.compose = value;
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
    pub fn is_cropped(&self) -> bool {
        self.cropped
    }
    pub fn frame_info(&self) -> crate::flow::definitions::FrameInfo {
        crate::flow::definitions::FrameInfo {
            w: self.w() as i32,
            h: self.h() as i32,
            fmt: self
                .info()
                .calculate_pixel_format()
                .expect("Only call frame_info() on classic bitmap_bgra formats"),
        }
    }

    pub fn check_dimensions<T>(w: usize, h: usize) -> Result<(), FlowError> {
        if w == 0 || h == 0 {
            return Err(nerror!(ErrorKind::InvalidArgument, "Bitmap dimensions cannot be zero"));
        };
        if w.saturating_mul(std::mem::size_of::<T>()) >= i32::MAX as usize / h {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Bitmap dimensions cannot be so large they would cause i32 overflow"
            ));
        }
        Ok(())
    }

    pub fn get_stride<T>(
        w: usize,
        h: usize,
        t_per_pixel: usize,
        alignment_in_bytes: usize,
    ) -> Result<u32, FlowError> {
        Bitmap::check_dimensions::<T>(w, t_per_pixel).map_err(|e| e.at(here!()))?;

        let un_padded_stride = w * t_per_pixel;
        let alignment = alignment_in_bytes / std::mem::size_of::<T>();
        if !alignment_in_bytes.is_multiple_of(std::mem::size_of::<T>()) {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Bitmap alignment must be multiple of type size"
            ));
        }

        let padding = if un_padded_stride.is_multiple_of(alignment) {
            0
        } else {
            alignment - (un_padded_stride % alignment)
        };

        let stride = un_padded_stride.saturating_add(padding);

        Bitmap::check_dimensions::<T>(stride, h).map_err(|e| e.at(here!()))?;

        Ok(stride as u32)
    }

    pub(crate) fn create_float(
        w: u32,
        h: u32,
        pixel_layout: PixelLayout,
        alpha_premultiplied: bool,
        alpha_meaningful: bool,
        color_space: ColorSpace,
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
        let zen_fmt = make_zen_pixel_format(
            SampleType::F32,
            pixel_layout,
            alpha_premultiplied,
            alpha_meaningful,
            color_space,
        );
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
        Bitmap::check_dimensions::<u8>(stride_bytes, h as usize).map_err(|e| e.at(here!()))?;

        let pixels = PixelBuf::new_raw_zeroed_aligned(w, h, zen_fmt, RowAlign::Cache64).map_err(
            |e| {
                let kind = match e.error() {
                    BufferError::AllocationFailed => ErrorKind::AllocationFailed,
                    _ => ErrorKind::InvalidArgument,
                };
                nerror!(
                    kind.clone(),
                    "Failed to allocate {}x{}x{} f32 bitmap ({} bytes). Reduce dimensions or increase RAM: {}",
                    w,
                    h,
                    t_per_pixel,
                    h as usize * stride_bytes,
                    e
                )
            },
        )?;

        Ok(Bitmap {
            pixels: Some(pixels),
            compose: BitmapCompositing::BlendWithSelf,
            cropped: false,
        })
    }

    pub fn create_u8(
        w: u32,
        h: u32,
        pixel_layout: PixelLayout,
        alpha_premultiplied: bool,
        alpha_meaningful: bool,
        color_space: ColorSpace,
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
        let zen_fmt = make_zen_pixel_format(
            SampleType::U8,
            pixel_layout,
            alpha_premultiplied,
            alpha_meaningful,
            color_space,
        );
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
        Bitmap::check_dimensions::<u8>(stride_bytes, h as usize).map_err(|e| e.at(here!()))?;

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

        if let BitmapCompositing::BlendWithMatte(c) = compositing_mode {
            let color_val = c.clone();
            if color_val != imageflow_types::Color::Transparent {
                b.get_window_u8()
                    .unwrap()
                    .fill_rect(0, 0, w, h, &color_val)
                    .map_err(|e| e.at(here!()))?;
            }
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

        let mut bitmap = Bitmap::create_u8(
            w,
            h,
            PixelLayout::RGBA,
            false,
            has_alpha,
            ColorSpace::StandardRGB,
            BitmapCompositing::ReplaceSelf,
        )?;
        {
            let mut window = bitmap.get_window_u8().unwrap();
            let dst_stride = window.info().t_stride() as usize;
            let dst = window.slice_mut();
            copy_pixel_view_to_bitmap(dst, dst_stride, &buf.as_view());
        }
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

    pub fn get_pixel_rgba32(&mut self, x: u32, y: u32) -> Option<rgb::RGBA8> {
        self.get_window_u8().and_then(|w| w.get_pixel_rgba8(x, y))
    }
}

struct FlowPixelBufferMut<'a, T> {
    slice: &'a mut [T],
    t_per_pixel: usize,
    t_per_row: usize,
    t_stride: usize,
    w: usize,
    h: usize,
}

impl<'a, T> FlowPixelBufferMut<'a, T> {
    pub fn empty() -> Self {
        Self { slice: &mut [], t_per_pixel: 0, t_per_row: 0, t_stride: 0, w: 0, h: 0 }
    }
    pub fn is_empty(&self) -> bool {
        self.slice.is_empty() || self.h == 0 || self.w == 0
    }

    pub fn try_cast_from<K>(
        from_slice: &'a mut [K],
        info: &'a BitmapInfo,
        require_trailing_padding: bool,
        trim_trailing_padding: bool,
    ) -> Result<Self, FlowError>
    where
        T: rgb::Pod,
        K: rgb::Pod,
    {
        let w = info.width() as usize;
        let h = info.height() as usize;
        let old_slice_len = from_slice.len();
        let old_stride = info.t_stride as usize;
        let old_t_per_pixel = info.t_per_pixel();
        if h == 0 || old_stride == 0 {
            return Ok(Self::empty());
        }
        match bytemuck::try_cast_slice_mut::<K, T>(from_slice) {
            Ok(mut slice) => {
                let (t_stride, t_per_row, t_per_pixel) = calculate_cast_buffer_results(
                    w,
                    h,
                    old_t_per_pixel,
                    old_stride,
                    old_slice_len,
                    slice.len(),
                    require_trailing_padding,
                )
                .map_err(|e| e.at(here!()))?;
                let padding = t_stride - t_per_row;
                if trim_trailing_padding && padding > 0 {
                    slice = &mut slice[..t_stride * h - padding];
                }
                let r = Self { slice, t_per_pixel, t_per_row, t_stride, w, h };
                //println!("try_cast_from::{}", &r);
                Ok(r)
            }
            Err(e) => Err(nerror!(ErrorKind::InvalidArgument, "Failed to cast slice: {}", e)),
        }
    }
}

fn calculate_cast_buffer_results(
    old_w: usize,
    old_h: usize,
    old_t_per_pixel: usize,
    old_stride: usize,
    old_slice_length: usize,
    new_slice_length: usize,
    require_trailing_padding: bool,
) -> Result<(usize, usize, usize), FlowError> {
    if !old_slice_length.is_multiple_of(new_slice_length) {
        panic!(
            "::try_cast_from: new casted slice length {} not a multiple of old slice length {}: ",
            new_slice_length, old_slice_length
        );
    }
    let (t_per_pixel, t_stride) = if old_slice_length > new_slice_length {
        let factor = old_slice_length / new_slice_length;
        let t_per_pixel = old_t_per_pixel / factor;
        let t_stride = old_stride / factor;
        (t_per_pixel, t_stride)
    } else if old_slice_length < new_slice_length {
        let inverse_factor = new_slice_length / old_slice_length;
        if !new_slice_length.is_multiple_of(old_slice_length) {
            panic!("::try_cast_from: new casted slice length {} not a multiple of old slice length {}: ", new_slice_length, old_slice_length);
        }
        let t_per_pixel = old_t_per_pixel * inverse_factor;
        let t_stride = old_stride * inverse_factor;
        (t_per_pixel, t_stride)
    } else {
        (old_t_per_pixel, old_stride)
    };

    let t_per_row = old_w * t_per_pixel;
    let padding = t_stride - t_per_row;
    let slice_len = new_slice_length;
    if new_slice_length < t_stride * old_h - padding {
        panic!(
            "::try_cast_from: new slice too short: {} < {} * {} - {}",
            new_slice_length, t_stride, old_h, padding
        );
    }
    if require_trailing_padding && new_slice_length < t_stride * old_h {
        return Err(nerror!(ErrorKind::InvalidArgument, "FlowPixelBuffer::try_cast_from: new slice too short (trailing padding {} required): {} < {} * {}", padding, new_slice_length, t_stride, old_h));
    }
    Ok((t_stride, t_per_row, t_per_pixel))
}

/// Iterator that yields scanlines from a bitmap window
pub struct ScanlineIterMut<'a, T> {
    info: &'a SurfaceInfo,
    // slice should not contain trailing padding
    remaining_slice: &'a mut [T],
    next_y: i32,
    t_per_pixel: usize,
    t_per_row: usize,
    t_stride: usize,
    w: usize,
    h: i32,
    finished: bool,
    reverse: bool,
}
// Display format for ScanlineIterMut
// ScanlineIterMut({W}x{H}x{t_per_pixel}, y={current_y}) ({t_per_pixel} {T} per px * {w} => {t_per_row} {T} per row + padding {t_stride - t_per_row} => stride {t_stride} * ({h} - {y}) - offset {0} => {required_length}. Slice length {remaining_slice.len()})
impl<'a, T> fmt::Display for ScanlineIterMut<'a, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name_of_t = std::any::type_name::<T>();
        let padding = self.t_stride as i32 - self.t_per_row as i32;
        let required_length = (self.t_stride as i32 * self.len() as i32) - padding;
        let remaining_slice_len = self.remaining_slice.len();
        let t_per_pixel = self.t_per_pixel;
        let w = self.w;
        let t_per_row = self.t_per_row;
        let t_stride = self.t_stride;
        let h = self.h;
        let current_y = self.next_y;
        let reverse = if self.reverse { "[reverse]" } else { "" };
        write!(f, "ScanlineIterMut{reverse}({w}x{h}x{t_per_pixel}, y={current_y}) ({t_per_pixel} {name_of_t} per px * {w} => {t_per_row} {name_of_t} per row + padding {padding} => stride {t_stride} * ({h} - {current_y}) - padding {padding} => {required_length}. Slice length {remaining_slice_len})")
    }
}

impl<'a, T> ScanlineIterMut<'a, T> {
    pub fn empty(info: &'a BitmapInfo) -> Self {
        Self {
            info: info.surface_info(),
            remaining_slice: &mut [],
            next_y: 0,
            t_per_pixel: 0,
            t_per_row: 0,
            t_stride: 0,
            w: 0,
            h: 0,
            finished: true,
            reverse: false,
        }
    }
    pub fn new(slice: &'a mut [T], info: &'a BitmapInfo, reverse: bool) -> Option<Self> {
        let t_per_pixel = info.t_per_pixel();
        let t_per_row = info.width() as usize * t_per_pixel;
        let t_stride = info.t_stride as usize;
        let w = info.width() as usize;
        let h = info.height() as usize;
        if h == 0 || t_per_row > t_stride {
            return Some(Self::empty(info));
        }
        if h > i32::MAX as usize {
            panic!("Height {} is too large", h);
        }
        let padding = t_stride - t_per_row;
        if slice.len() < t_stride * h - padding {
            return None;
        }
        let start_y = if reverse { h as i32 - 1 } else { 0 };
        let slice_cropped = &mut slice[..t_stride * h - padding];
        let r = Self {
            info: info.surface_info(),
            remaining_slice: slice_cropped,
            next_y: start_y,
            t_per_pixel,
            t_per_row,
            t_stride,
            w,
            h: h as i32,
            finished: false,
            reverse,
        };
        //println!("new::{}", &r);
        Some(r)
    }
    pub fn try_cast_from<K>(
        from_slice: &'a mut [K],
        info: &'a BitmapInfo,
        reverse: bool,
    ) -> Result<Self, FlowError>
    where
        T: rgb::Pod,
        K: rgb::Pod,
    {
        if info.height() > i32::MAX as u32 {
            panic!("Height {} is too large", info.height());
        }
        let h = info.height() as i32;
        let next_y = if reverse { h - 1 } else { 0 };
        let buffer = FlowPixelBufferMut::try_cast_from(from_slice, info, false, true)
            .map_err(|e| e.at(here!()))?;
        Ok(Self {
            info: info.surface_info(),
            remaining_slice: buffer.slice,
            next_y,
            t_per_pixel: buffer.t_per_pixel,
            t_per_row: buffer.t_per_row,
            t_stride: buffer.t_stride,
            w: buffer.w,
            h,
            finished: false,
            reverse,
        })
    }
}

pub struct Scanline<'a, T> {
    y: usize,
    info: &'a SurfaceInfo,
    row: &'a mut [T],
    t_per_pixel: usize,
    w: usize,
    h: usize,
}

impl<'a, T> fmt::Display for Scanline<'a, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Scanline<{}[{}]>[y={}]({}x{}x{})",
            std::any::type_name::<T>(),
            self.row.len(),
            self.y,
            self.w,
            self.h,
            self.t_per_pixel
        )
    }
}
impl<'a, T> Scanline<'a, T> {
    pub fn info(&self) -> &SurfaceInfo {
        self.info
    }
    #[inline]
    pub fn width(&self) -> usize {
        self.w
    }
    #[inline]
    pub fn height(&self) -> usize {
        self.h
    }
    #[inline]
    pub fn t_per_pixel(&self) -> usize {
        self.t_per_pixel
    }
    #[inline]
    pub fn row(&self) -> &[T] {
        self.row
    }
    #[inline]
    pub fn row_mut(&mut self) -> &mut [T] {
        self.row
    }

    #[inline]
    pub fn y(&self) -> usize {
        self.y
    }
}

impl<'a, T> ExactSizeIterator for ScanlineIterMut<'a, T> {
    #[inline]
    fn len(&self) -> usize {
        self.length()
    }
}

impl<'a, T> ScanlineIterMut<'a, T> {
    #[inline]
    pub fn length(&self) -> usize {
        //eprintln!("length::{} (h={}, y={}, finished={})", len, self.h, self.next_y, self.finished);
        {
            if self.finished {
                return 0;
            }
            if self.reverse {
                (self.next_y + 1) as usize
            } else {
                (self.h - self.next_y) as usize
            }
        }
    }
}

impl<'a, T> Iterator for ScanlineIterMut<'a, T> {
    type Item = Scanline<'a, T>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.length() == 0 {
            //eprintln!("next::none{}", &self);
            return None;
        }
        self.finished = self.length() <= 1;
        // Take ownership of the slice temporarily
        let slice = std::mem::take(&mut self.remaining_slice);

        let chop_len = if self.next_y + 1 == self.h { self.t_per_row } else { self.t_stride };
        if slice.len() < chop_len {
            panic!("Remaining_slice length {} is less than chop_len {}, this should never happen. \n{}: ", slice.len(), chop_len, self);
        }

        // Safe split
        let (a, b) = if self.reverse {
            slice.split_at_mut(slice.len() - chop_len)
        } else {
            slice.split_at_mut(chop_len)
        };

        let return_row = if self.reverse {
            self.remaining_slice = a;
            &mut b[..self.t_per_row]
        } else {
            self.remaining_slice = b;
            &mut a[..self.t_per_row]
        };
        let y = self.next_y;

        if self.reverse {
            self.next_y -= 1;
        } else {
            self.next_y += 1;
        }

        //eprintln!("next::Some{}", &r.as_ref().unwrap());
        //eprintln!("{}", &self);
        Some(Scanline {
            y: y as usize,
            info: self.info,
            row: return_row,
            t_per_pixel: self.t_per_pixel,
            w: self.w,
            h: self.h as usize,
        })
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.finished {
            (0, Some(0))
        } else {
            let remaining = self.length();
            (remaining, Some(remaining))
        }
    }
}

impl<'a> BitmapWindowMut<'a, RGBA8> {
    pub fn to_window_u8(&mut self) -> Result<BitmapWindowMut<'_, u8>, FlowError> {
        let buffer = FlowPixelBufferMut::try_cast_from(self.slice, &self.info, false, false)
            .map_err(|e| e.at(here!()))?;

        let mut info = self.info.clone();
        info.t_per_pixel = buffer.t_per_pixel as u32;
        info.t_stride = buffer.t_stride as u32;

        Ok(BitmapWindowMut { slice: buffer.slice, info, is_sub_window: self.is_sub_window })
    }

    pub fn apply_matte(&mut self, matte: imageflow_types::Color) -> Result<(), FlowError> {
        crate::graphics::blend::apply_matte(self, matte)
    }

    pub fn fill_rectangle(
        &mut self,
        color: imageflow_helpers::colors::Color32,
        x: u32,
        y: u32,
        x2: u32,
        y2: u32,
    ) -> Result<(), FlowError> {
        if let BitmapCompositing::BlendWithMatte(_) = self.info().compose()
            && (self.is_sub_window || (x, y, x2, y2) != (0, 0, self.w(), self.h()))
        {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Cannot draw a rectangle on a sub-rectangle of a bitmap in BlendWithMatte mode"
            ));
        }
        if y2 == y || x2 == x {
            return Ok(());
        } // Don't fail on zero width rect
        if y2 <= y || x2 <= x || x2 > self.w() || y2 > self.h() {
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
        if self.info().pixel_layout() != PixelLayout::RGBA {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Only RGBA supported for fill_rectangle"
            ));
        }
        let rgba = color.to_rgba8();

        let mut top = self.window(x, y, x2, y2).unwrap();
        for line in top.scanlines() {
            line.row.fill(rgba);
        }
        Ok(())
    }
}
impl<'a> BitmapWindowMut<'a, u8> {
    pub fn to_window_rgba32(&mut self) -> Result<BitmapWindowMut<'_, rgb::RGBA8>, FlowError> {
        if self.info.pixel_layout() != PixelLayout::RGBA {
            return Err(nerror!(ErrorKind::InvalidArgument, "Bitmap is not RGBA"));
        }

        let buffer = FlowPixelBufferMut::try_cast_from(self.slice, &self.info, false, false)
            .map_err(|e| e.at(here!()))?;

        let mut info = self.info.clone();
        info.t_per_pixel = buffer.t_per_pixel as u32;
        info.t_stride = buffer.t_stride as u32;

        Ok(BitmapWindowMut { slice: buffer.slice, info, is_sub_window: self.is_sub_window })
    }

    /// Creates an iterator over RGBA scanlines. Stride padding is not included.
    pub fn scanlines_rgba(&mut self) -> Result<ScanlineIterMut<'_, rgb::RGBA8>, FlowError> {
        if self.info.pixel_layout() != PixelLayout::RGBA {
            return Err(nerror!(ErrorKind::InvalidArgument, "Bitmap is not RGBA"));
        }
        ScanlineIterMut::try_cast_from::<u8>(self.slice, &self.info, false)
    }

    /// Creates an iterator over RGBA scanlines in reverse order. Stride padding is not included.
    pub fn scanlines_rgba_reverse(&mut self) -> Result<ScanlineIterMut<'_, rgb::RGBA8>, FlowError> {
        ScanlineIterMut::try_cast_from::<u8>(self.slice, &self.info, true)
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
        self.fill_rectangle(color_srgb_argb, x, y, x2, y2).map_err(|e| e.at(here!()))
    }
    pub fn fill_rectangle(
        &mut self,
        color: imageflow_helpers::colors::Color32,
        x: u32,
        y: u32,
        x2: u32,
        y2: u32,
    ) -> Result<(), FlowError> {
        if let BitmapCompositing::BlendWithMatte(_) = self.info().compose()
            && (self.is_sub_window || (x, y, x2, y2) != (0, 0, self.w(), self.h()))
        {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Cannot draw a rectangle on a sub-rectangle of a bitmap in BlendWithMatte mode"
            ));
        }
        if y2 == y || x2 == x {
            return Ok(());
        } // Don't fail on zero width rect
        if y2 <= y || x2 <= x || x2 > self.w() || y2 > self.h() {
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
        if self.info().pixel_layout() != PixelLayout::RGBA {
            return Err(nerror!(
                ErrorKind::InvalidArgument,
                "Only RGBA supported for fill_rectangle"
            ));
        }
        let rgba = color.to_rgba8();

        let mut top = self.window(x, y, x2, y2).unwrap();

        for line in top.scanlines_rgba().unwrap() {
            line.row.fill(rgba);
        }

        Ok(())
    }

    pub fn set_alpha_to_255(&mut self) -> Result<(), FlowError> {
        for mut line in self.scanlines() {
            crate::graphics::swizzle::set_alpha_to_255(line.row_mut());
        }
        Ok(())
    }
    pub fn normalize_unused_alpha(&mut self) -> Result<(), FlowError> {
        if self.info().alpha_meaningful() {
            return Ok(());
        }
        self.set_alpha_to_255()?;
        Ok(())
    }

    pub fn get_pixel_rgba8(&self, x: u32, y: u32) -> Option<rgb::RGBA8> {
        if self.t_per_pixel() != 4 || !self.slice.len().is_multiple_of(4) {
            return None;
        }
        let index = (y * self.info.t_stride + x * 4) as usize;
        let pixel = bytemuck::cast_slice::<u8, rgb::RGBA8>(&self.slice[index..index + 4]);
        Some(pixel[0])
    }
}
impl<'a, T> BitmapWindowMut<'a, T>
where
    T: Pod,
{
    /// Creates an iterator over scanlines. Padding is not included.
    pub fn scanlines(&mut self) -> ScanlineIterMut<'_, T> {
        ScanlineIterMut::new(self.slice, &self.info, false).unwrap()
    }

    /// Creates an iterator over scanlines in reverse order. Padding is not included.
    pub fn scanlines_reverse(&mut self) -> ScanlineIterMut<'_, T> {
        ScanlineIterMut::new(self.slice, &self.info, true).unwrap()
    }
}
#[test]
fn test_scanline_for_1x1() {
    let mut c = BitmapsContainer::with_capacity(1);
    let b1 = c
        .create_bitmap_u8(
            1,
            1,
            PixelLayout::RGBA,
            false,
            true,
            ColorSpace::StandardRGB,
            BitmapCompositing::ReplaceSelf,
        )
        .unwrap();
    let mut bitmap = c.try_borrow_mut(b1).unwrap();
    let mut window = bitmap.get_window_u8().unwrap();
    window.fill_rectangle(Color32(0xFF0000FF), 0, 0, 1, 1).unwrap();
    let mut row_count = 0;
    for scanline in window.scanlines() {
        assert_eq!(scanline.row.len(), scanline.w * scanline.t_per_pixel());
        eprintln!("{}\n{:?}", scanline, scanline.row);
        assert_eq!(scanline.row, &[0x00, 0x00, 0xFF, 0xFF]);
        row_count += 1;
    }
    assert_eq!(row_count, window.info().height() as usize);
}

// Example usage test
#[test]
fn test_scanline_iterator_rgba32() {
    let mut c = BitmapsContainer::with_capacity(1);
    let b1 = c
        .create_bitmap_u8(
            5,
            5,
            PixelLayout::RGBA,
            false,
            true,
            ColorSpace::StandardRGB,
            BitmapCompositing::ReplaceSelf,
        )
        .unwrap();

    let mut bitmap = c.try_borrow_mut(b1).unwrap();
    let mut window = bitmap.get_window_u8().unwrap();
    for y in 0..window.info().height() {
        for x in 0..window.info().width() {
            let color = Color32::from_rgba(x as u8, y as u8, 0, 255);
            window.fill_rectangle(color, x, y, x + 1, y + 1).unwrap();
        }
    }
    // Test u8 scanlines
    for scanline in window.scanlines() {
        assert_eq!(scanline.row.len(), scanline.w * scanline.t_per_pixel());
        println!("{}\n{:?}", scanline, scanline.row);
        for x in (0..scanline.w).step_by(4) {
            assert_eq!(scanline.row[x..x + 4], [(x / 4) as u8, scanline.y as u8, 0, 255]);
        }
    }
    let mut row_count = 0;
    for scanline in window.scanlines_rgba().unwrap() {
        assert_eq!(scanline.row.len(), scanline.w);
        row_count += 1;
    }
    assert_eq!(row_count, window.info().height() as usize);
    // Test RGBA scanlines
    for scanline in window.scanlines_rgba().unwrap() {
        assert_eq!(scanline.row.len(), scanline.w);
        // Each item is one RGBA pixel
        println!("{}\n{:?}", scanline, scanline.row);
        for x in 0..scanline.w {
            print!("{} ", scanline.row[x]);
            assert_eq!(scanline.row[x], rgb::RGBA8::new(x as u8, scanline.y as u8, 0x00, 0xFF));
        }
    }
}

#[test]
fn test_scanline_iterator_f32_reverse() {
    let mut c = BitmapsContainer::with_capacity(1);
    let b1 = c
        .create_bitmap_f32(10, 10, PixelLayout::RGBA, false, true, ColorSpace::StandardRGB)
        .unwrap();

    let mut bitmap = c.try_borrow_mut(b1).unwrap();
    let mut window = bitmap.get_window_f32().unwrap();

    for scanline in window.scanlines_reverse() {
        assert_eq!(scanline.row.len(), scanline.w * scanline.t_per_pixel());
    }
    for scanline in window.scanlines() {
        assert_eq!(scanline.row.len(), scanline.w * scanline.t_per_pixel());
    }
}

#[test]
fn test_pixelbuf_formats_and_f32_roundtrip() {
    for &cs in &[ColorSpace::StandardRGB, ColorSpace::LinearRGB] {
        for &(layout, alpha_premul, alpha_meaningful) in &[
            (PixelLayout::RGBA, false, true),
            (PixelLayout::RGBA, true, true),
            (PixelLayout::RGBA, false, false),
            (PixelLayout::RGB, false, false),
            (PixelLayout::Gray, false, false),
        ] {
            let mut b_u8 = Bitmap::create_u8(
                7,
                5,
                layout,
                alpha_premul,
                alpha_meaningful,
                cs,
                BitmapCompositing::ReplaceSelf,
            )
            .unwrap();
            let info = b_u8.info();
            assert_eq!((info.width(), info.height()), (7, 5));
            assert_eq!(info.pixel_layout(), layout);
            assert_eq!(info.color_space(), cs);
            assert_eq!(info.alpha_meaningful(), alpha_meaningful);
            assert_eq!(info.alpha_premultiplied(), alpha_premul && alpha_meaningful);
            assert!(b_u8.get_window_u8().is_some());
            assert!(b_u8.get_window_f32().is_none());

            let mut b_f32 =
                Bitmap::create_float(7, 5, layout, alpha_premul, alpha_meaningful, cs).unwrap();
            let info_f = b_f32.info();
            assert_eq!((info_f.width(), info_f.height()), (7, 5));
            assert_eq!(info_f.pixel_layout(), layout);
            assert_eq!(info_f.color_space(), cs);
            assert_eq!(info_f.alpha_meaningful(), alpha_meaningful);
            assert!(b_f32.get_window_f32().is_some());
            assert!(b_f32.get_window_u8().is_none());
            if layout == PixelLayout::RGBA {
                assert!(b_f32.get_window_rgba_f32().is_some());
            }
        }
    }
}

#[test]
fn test_crop_is_zero_copy_and_validates_bounds() {
    let mut b = Bitmap::create_u8(
        8,
        6,
        PixelLayout::RGBA,
        false,
        true,
        ColorSpace::StandardRGB,
        BitmapCompositing::ReplaceSelf,
    )
    .unwrap();
    {
        let mut w = b.get_window_u8().unwrap();
        for y in 0..6u32 {
            for x in 0..8u32 {
                let row = w.row_mut(y as usize).unwrap();
                row[x as usize * 4..x as usize * 4 + 4]
                    .copy_from_slice(&[x as u8, y as u8, 42, 255]);
            }
        }
    }
    let (orig_ptr, orig_stride) = {
        let (s, stride) = b.pixel_buf().as_strided().unwrap();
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
        let (s, stride) = b.pixel_buf().as_strided().unwrap();
        (s.as_ptr(), stride)
    };
    assert_eq!(cropped_stride, orig_stride);
    assert_eq!(cropped_ptr as usize, orig_ptr as usize + orig_stride + 2 * 4);
    assert_eq!(b.get_pixel_rgba32(0, 0), Some(rgb::RGBA8::new(2, 1, 42, 255)));
    assert_eq!(b.get_pixel_rgba32(3, 2), Some(rgb::RGBA8::new(5, 3, 42, 255)));
}

#[test]
fn test_set_alpha_meaningful_relabels_in_place() {
    let mut b = Bitmap::create_u8(
        4,
        4,
        PixelLayout::RGBA,
        false,
        true,
        ColorSpace::StandardRGB,
        BitmapCompositing::ReplaceSelf,
    )
    .unwrap();
    let ptr_before = b.pixel_buf().as_strided().unwrap().0.as_ptr();
    assert!(b.info().alpha_meaningful());
    assert_eq!(b.pixel_buf().format(), &ZenPixelFormat::RGBA8_SRGB);

    b.set_alpha_meaningful(false);
    assert!(!b.info().alpha_meaningful());
    assert_eq!(b.pixel_buf().format(), &ZenPixelFormat::RGBX8_SRGB);
    assert_eq!(b.pixel_buf().as_strided().unwrap().0.as_ptr(), ptr_before);

    b.set_alpha_meaningful(true);
    assert!(b.info().alpha_meaningful());
    assert_eq!(b.pixel_buf().format(), &ZenPixelFormat::RGBA8_SRGB);
    assert_eq!(b.pixel_buf().as_strided().unwrap().0.as_ptr(), ptr_before);
}

#[test]
fn test_from_decoded_pixel_buf_zero_copy_and_fallbacks() {
    // 1. RGBA8 -> zero-copy (exact same backing pointer)
    let mut rgba_buf =
        PixelBuf::new_raw_zeroed_aligned(4, 3, ZenPixelFormat::RGBA8_SRGB, RowAlign::Cache64)
            .unwrap();
    rgba_buf.as_strided_mut().unwrap().0[..4].copy_from_slice(&[10, 20, 30, 40]);
    let orig_ptr = rgba_buf.as_strided().unwrap().0.as_ptr();
    let mut bm = Bitmap::from_decoded_pixel_buf(rgba_buf, true).unwrap();
    assert_eq!(bm.pixel_buf().as_strided().unwrap().0.as_ptr(), orig_ptr);
    assert!(bm.info().alpha_meaningful());
    assert_eq!(bm.get_pixel_rgba32(0, 0), Some(rgb::RGBA8::new(10, 20, 30, 40)));

    // 2. RGBX8 -> zero-copy with alpha_meaningful=false
    let rgbx_buf =
        PixelBuf::new_raw_zeroed_aligned(4, 3, ZenPixelFormat::RGBX8_SRGB, RowAlign::Cache64)
            .unwrap();
    let orig_ptr = rgbx_buf.as_strided().unwrap().0.as_ptr();
    let bm = Bitmap::from_decoded_pixel_buf(rgbx_buf, false).unwrap();
    assert_eq!(bm.pixel_buf().as_strided().unwrap().0.as_ptr(), orig_ptr);
    assert!(!bm.info().alpha_meaningful());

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
    let mut bm = Bitmap::from_decoded_pixel_buf(cmyk_inv_buf, false).unwrap();
    assert_eq!(bm.pixel_buf().as_strided().unwrap().0.as_ptr(), orig_ptr);
    assert_eq!(bm.get_pixel_rgba32(0, 0), Some(rgb::RGBA8::new(1, 2, 3, 4)));

    // 4. CMYK8 -> in-place inversion (same pointer, bytes inverted)
    let cmyk_fmt = ZenPixelFormat::cmyk8(None).unwrap();
    let mut cmyk_buf = PixelBuf::new_raw_zeroed_aligned(2, 2, cmyk_fmt, RowAlign::Cache64).unwrap();
    cmyk_buf.as_strided_mut().unwrap().0[..4].copy_from_slice(&[10, 20, 30, 40]);
    let orig_ptr = cmyk_buf.as_strided().unwrap().0.as_ptr();
    let mut bm = Bitmap::from_decoded_pixel_buf(cmyk_buf, false).unwrap();
    assert_eq!(bm.pixel_buf().as_strided().unwrap().0.as_ptr(), orig_ptr);
    assert_eq!(bm.get_pixel_rgba32(0, 0), Some(rgb::RGBA8::new(245, 235, 225, 215)));

    // 5. BGRA8 -> in-place swizzle (same pointer, B<->R swapped)
    let bgra_fmt = ZenPixelFormat::new(SampleLayout::BGRA8, ZenColorSpace::SRGB_ALPHA).unwrap();
    let mut bgra_buf = PixelBuf::new_raw_zeroed_aligned(2, 2, bgra_fmt, RowAlign::Cache64).unwrap();
    bgra_buf.as_strided_mut().unwrap().0[..4].copy_from_slice(&[30, 20, 10, 200]);
    let orig_ptr = bgra_buf.as_strided().unwrap().0.as_ptr();
    let mut bm = Bitmap::from_decoded_pixel_buf(bgra_buf, true).unwrap();
    assert_eq!(bm.pixel_buf().as_strided().unwrap().0.as_ptr(), orig_ptr);
    assert_eq!(bm.get_pixel_rgba32(0, 0), Some(rgb::RGBA8::new(10, 20, 30, 200)));

    // 6. RGB8 -> fallback expansion to RGBA with alpha=255
    let mut rgb_buf =
        PixelBuf::new_raw_zeroed_aligned(2, 1, ZenPixelFormat::RGB8_SRGB, RowAlign::Cache64)
            .unwrap();
    rgb_buf.as_strided_mut().unwrap().0[..6].copy_from_slice(&[11, 22, 33, 44, 55, 66]);
    let mut bm = Bitmap::from_decoded_pixel_buf(rgb_buf, false).unwrap();
    assert_eq!(bm.get_pixel_rgba32(0, 0), Some(rgb::RGBA8::new(11, 22, 33, 255)));
    assert_eq!(bm.get_pixel_rgba32(1, 0), Some(rgb::RGBA8::new(44, 55, 66, 255)));

    // 7. GRAY8 -> fallback expansion to RGBA
    let mut gray_buf =
        PixelBuf::new_raw_zeroed_aligned(2, 1, ZenPixelFormat::GRAY8_SRGB, RowAlign::Cache64)
            .unwrap();
    gray_buf.as_strided_mut().unwrap().0[..2].copy_from_slice(&[77, 188]);
    let mut bm = Bitmap::from_decoded_pixel_buf(gray_buf, false).unwrap();
    assert_eq!(bm.get_pixel_rgba32(0, 0), Some(rgb::RGBA8::new(77, 77, 77, 255)));
    assert_eq!(bm.get_pixel_rgba32(1, 0), Some(rgb::RGBA8::new(188, 188, 188, 255)));
}

#[test]
fn test_dimension_validation_errors() {
    let err = Bitmap::create_u8(
        0,
        10,
        PixelLayout::RGBA,
        false,
        true,
        ColorSpace::StandardRGB,
        BitmapCompositing::ReplaceSelf,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind, ErrorKind::InvalidArgument);

    let err = Bitmap::create_u8(
        i32::MAX as u32 + 1,
        1,
        PixelLayout::RGBA,
        false,
        true,
        ColorSpace::StandardRGB,
        BitmapCompositing::ReplaceSelf,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind, ErrorKind::InvalidArgument);

    let err = Bitmap::create_u8(
        100_000,
        100_000,
        PixelLayout::RGBA,
        false,
        true,
        ColorSpace::StandardRGB,
        BitmapCompositing::ReplaceSelf,
    )
    .err()
    .unwrap();
    assert_eq!(err.kind, ErrorKind::InvalidArgument);

    let err = Bitmap::create_float(0, 10, PixelLayout::RGBA, false, true, ColorSpace::LinearRGB)
        .err()
        .unwrap();
    assert_eq!(err.kind, ErrorKind::InvalidArgument);
}
