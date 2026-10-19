//! Showing the renderer's frame in the window: the UIView's Core Animation layer, no GPU device of our own.
//!
//! The renderer paints into one frame buffer ([`FrameMem`]). The window's layer gets a column of horizontal *strip*
//! sublayers; each strip's `contents` is a `CGImage` over its own rows of that buffer (a data provider pointing into
//! it, no copy on our side). After a frame, only the strips whose rows changed get a new image - a typed key updates
//! one or two strips - and Core Animation copies just those rows when the transaction commits. Memory: our buffer,
//! plus Core Animation's copy of what it shows; no texture, no swap chain.
//!
//! The buffer is shared with the images through an `Arc`: an image keeps the buffer alive until Core Animation
//! releases it, so a buffer replaced on resize is freed only once nothing shows it any more.

use std::cell::UnsafeCell;
use std::sync::Arc;

/// The frame buffer: premultiplied RGBA rows, `stride` pixels apart.
pub struct FrameMem {
    bytes: UnsafeCell<Box<[u8]>>,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
}

// SAFETY: the bytes are written only on the UI thread (the renderer's paint) and read by Core Animation when the UI
// thread commits its transaction - never at the same time. Other threads only drop their `Arc` (an image released by
// Core Animation), which never touches the bytes.
unsafe impl Send for FrameMem {}
unsafe impl Sync for FrameMem {}

impl FrameMem {
    pub fn new(width: u32, height: u32) -> Arc<Self> {
        // Rows padded to 16 pixels (64 bytes), a comfortable alignment for Core Animation's row copies.
        let stride = width.div_ceil(16) * 16;
        Arc::new(FrameMem {
            bytes: UnsafeCell::new(vec![0u8; stride as usize * height as usize * 4].into_boxed_slice()),
            width,
            height,
            stride,
        })
    }

    /// The bytes, for the renderer to paint into.
    ///
    /// # Safety
    /// Only on the UI thread, and not while a slice from an earlier call is alive.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn bytes_mut(&self) -> &mut [u8] {
        unsafe { &mut *self.bytes.get() }
    }

    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    fn ptr(&self) -> *const u8 {
        // SAFETY: only the address is taken.
        unsafe { (*self.bytes.get()).as_ptr() }
    }
}

/// Strips the layer is cut into: a change repaints and re-uploads only the strips it touches.
#[cfg_attr(not(target_os = "ios"), allow(dead_code))]
pub const STRIPS: u32 = 16;

#[cfg(target_os = "ios")]
mod imp {
    use std::ffi::c_void;
    use std::sync::Arc;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{msg_send, msg_send_id, Encode, Encoding};

    use super::{FrameMem, STRIPS};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }
    // SAFETY: the layouts of Core Graphics' `CGPoint`, `CGSize` and `CGRect` (CGFloat = f64 on 64-bit iOS).
    unsafe impl Encode for CGPoint {
        const ENCODING: Encoding = Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
    }
    unsafe impl Encode for CGSize {
        const ENCODING: Encoding = Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
    }
    unsafe impl Encode for CGRect {
        const ENCODING: Encoding = Encoding::Struct("CGRect", &[CGPoint::ENCODING, CGSize::ENCODING]);
    }

    type CGColorSpaceRef = *mut c_void;
    type CGDataProviderRef = *mut c_void;
    type CGImageRef = *mut c_void;
    /// `kCGImageAlphaNoneSkipLast`: RGBX, the frame is opaque (the compositor need not blend it).
    const ALPHA_NONE_SKIP_LAST: u32 = 5;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> CGColorSpaceRef;
        fn CGColorSpaceRelease(space: CGColorSpaceRef);
        fn CGDataProviderCreateWithData(
            info: *mut c_void,
            data: *const c_void,
            size: usize,
            release: Option<unsafe extern "C" fn(*mut c_void, *const c_void, usize)>,
        ) -> CGDataProviderRef;
        fn CGDataProviderRelease(provider: CGDataProviderRef);
        #[allow(clippy::too_many_arguments)]
        fn CGImageCreate(
            width: usize,
            height: usize,
            bits_per_component: usize,
            bits_per_pixel: usize,
            bytes_per_row: usize,
            space: CGColorSpaceRef,
            bitmap_info: u32,
            provider: CGDataProviderRef,
            decode: *const f64,
            should_interpolate: bool,
            intent: i32,
        ) -> CGImageRef;
        fn CGImageRelease(image: CGImageRef);
    }

    // The CALayer / CATransaction classes.
    #[link(name = "QuartzCore", kind = "framework")]
    extern "C" {}

    /// A data provider's release: drop the buffer reference the image held.
    unsafe extern "C" fn release_frame(info: *mut c_void, _data: *const c_void, _size: usize) {
        // SAFETY: `info` is the `Arc<FrameMem>` given to the provider by `Strips::show` (one strong count).
        drop(unsafe { Arc::from_raw(info as *const FrameMem) });
    }

    /// The strip sublayers of the window's layer.
    pub struct Strips {
        strips: Vec<Retained<AnyObject>>,
        space: CGColorSpaceRef,
    }

    impl Strips {
        /// Add the strips to `layer` (the UIView's layer), for a `width`x`height` frame (physical px) at `scale`
        /// pixels per point.
        ///
        /// # Safety
        /// `layer` is the live `CALayer` of the window's view.
        pub unsafe fn new(layer: &AnyObject, width: u32, height: u32, scale: f64) -> Option<Self> {
            let cls = AnyClass::get("CALayer")?;
            let strip_h = height.div_ceil(STRIPS);
            let mut strips = Vec::new();
            for i in 0..STRIPS {
                let y0 = (i * strip_h).min(height);
                let y1 = ((i + 1) * strip_h).min(height);
                // SAFETY: plain CALayer construction and setters.
                unsafe {
                    let strip: Retained<AnyObject> = msg_send_id![cls, new];
                    let frame = CGRect {
                        origin: CGPoint { x: 0.0, y: y0 as f64 / scale },
                        size: CGSize { width: width as f64 / scale, height: (y1 - y0) as f64 / scale },
                    };
                    let _: () = msg_send![&*strip, setFrame: frame];
                    let _: () = msg_send![&*strip, setContentsScale: scale];
                    let _: () = msg_send![&*strip, setOpaque: Bool::YES];
                    let _: () = msg_send![layer, addSublayer: &*strip];
                    strips.push(strip);
                }
            }
            // SAFETY: a plain Core Graphics constructor, released in `Drop`.
            let space = unsafe { CGColorSpaceCreateDeviceRGB() };
            Some(Strips { strips, space })
        }

        /// Show rows `[top, bottom)` of `frame`: every strip they touch gets a new image of its rows.
        pub fn show(&self, frame: &Arc<FrameMem>, top: u32, bottom: u32) {
            let strip_h = frame.height.div_ceil(STRIPS);
            let row = frame.stride as usize * 4;
            let Some(cls) = AnyClass::get("CATransaction") else { return };
            // SAFETY: class methods of CATransaction, balanced begin / commit; the images are created over rows of the
            // frame kept alive by the `Arc` handed to their provider, and released here after the layer retained them.
            unsafe {
                let _: () = msg_send![cls, begin];
                // No implicit cross-fade when a strip's contents change.
                let _: () = msg_send![cls, setDisableActions: Bool::YES];
                for (i, strip) in self.strips.iter().enumerate() {
                    let y0 = (i as u32 * strip_h).min(frame.height);
                    let y1 = ((i as u32 + 1) * strip_h).min(frame.height);
                    if y1 <= y0 || y1 <= top || y0 >= bottom {
                        continue;
                    }
                    let size = (y1 - y0) as usize * row;
                    let data = frame.ptr().add(y0 as usize * row);
                    let info = Arc::into_raw(frame.clone()) as *mut c_void;
                    let provider = CGDataProviderCreateWithData(info, data.cast(), size, Some(release_frame));
                    if provider.is_null() {
                        drop(Arc::from_raw(info as *const FrameMem));
                        continue;
                    }
                    let image = CGImageCreate(
                        frame.width as usize,
                        (y1 - y0) as usize,
                        8,
                        32,
                        row,
                        self.space,
                        ALPHA_NONE_SKIP_LAST,
                        provider,
                        std::ptr::null(),
                        false,
                        0,
                    );
                    CGDataProviderRelease(provider);
                    if image.is_null() {
                        continue;
                    }
                    let _: () = msg_send![&**strip, setContents: image as *mut AnyObject];
                    CGImageRelease(image);
                }
                let _: () = msg_send![cls, commit];
            }
        }
    }

    impl Drop for Strips {
        fn drop(&mut self) {
            for strip in &self.strips {
                // SAFETY: detach the strip from the view's layer (it is released with `strips`).
                unsafe {
                    let _: () = msg_send![&**strip, removeFromSuperlayer];
                }
            }
            // SAFETY: created in `new`, released once.
            unsafe { CGColorSpaceRelease(self.space) };
        }
    }
}

#[cfg(not(target_os = "ios"))]
mod imp {
    use std::sync::Arc;

    use super::FrameMem;

    /// Off iOS (the shell is type-checked on the development host), nothing is shown.
    pub struct Strips;

    impl Strips {
        pub fn show(&self, _frame: &Arc<FrameMem>, _top: u32, _bottom: u32) {}
    }
}

pub use imp::Strips;
