// HDR capture (Mac). The screen shows HDR pictures (photos, videos) brighter than normal
// white. We capture that full range, then map it into the normal range of the stream on the
// GPU ("tone mapping") with Apple's mapper (CIToneMapHeadroom), then a blend and photo-style
// controls set live in tone.rs. Defaults, measured against a macOS screenshot of a paused HDR video:
// bright parts 29.7 dB; Apple's alone 20.1 dB. The result is a normal 4:2:0 frame for the
// encoder.

/// Blend (`a`: captured, `m`: Apple's mapping), then the photo-style controls (tone.rs).
/// Every control at 0 changes nothing.
const MAP: &str = r#"
kernel vec4 map(__sample a, __sample m, float exposure, float contrast, float highlights,
                float shadows, float warmth, float tint, float saturation) {
    float v = max(max(a.r, a.g), a.b);
    vec3 c = mix(a.rgb, m.rgb, smoothstep(0.3, 1.0, v));
    c = max(c, vec3(0.0)) * exp2(exposure + 0.6); // 0.6: base look (below)
    c *= vec3(1.0 + 0.15 * warmth + 0.05 * tint, 1.0 - 0.1 * tint, 1.0 - 0.15 * warmth + 0.05 * tint);
    float luma = dot(c, vec3(0.2126, 0.7152, 0.0722));
    c = max(mix(vec3(luma), c, 1.0 + saturation), vec3(0.0));
    vec3 g = pow(c, vec3(1.0 / 2.2));
    float l = dot(g, vec3(0.2126, 0.7152, 0.0722));
    g = (g - 0.5) * (1.0 + contrast) + 0.5;
    g += 0.25 * shadows * (1.0 - smoothstep(0.0, 0.5, l));
    g += 0.25 * highlights * smoothstep(0.5, 1.0, l);
    // Base look, tuned by eye on 2026-12-16 (old controls: exposure 0.6, contrast 1.02,
    // gain 1.04, lift 0.045 (+0.015 red and green), gamma 0.94).
    g = (g - 0.5) * 1.02 + 0.5;
    g *= 1.04;
    g += vec3(0.06, 0.06, 0.045) * (1.0 - g);
    g = pow(max(g, vec3(0.0)), vec3(1.0 / 0.94));
    return vec4(pow(max(g, vec3(0.0)), vec3(2.2)), a.a);
}
"#;


use std::time::Instant;

use apple_cf::cv::{CVPixelBuffer, CVPixelBufferPool};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceSRGB};
use objc2_core_image::{CIColorKernel, CIContext, CIFilter, CIImage};
use objc2_foundation::NSArray;
use objc2_core_video::{
    CVAttachmentMode, kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2,
    kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2, kCVImageBufferYCbCrMatrixKey,
    kCVImageBufferYCbCrMatrix_ITU_R_709_2,
};
use objc2_foundation::{NSNumber, NSObjectNSKeyValueCoding, NSString};

pub struct ToneMapper {
    context: Retained<CIContext>,
    kernel: Retained<CIColorKernel>,
    /// Apple's tone mapper.
    apple: Retained<CIFilter>,
    pool: CVPixelBufferPool,
    srgb: objc2_core_foundation::CFRetained<CGColorSpace>,
    /// How much brighter than normal white the screen shows right now (1.0: no HDR).
    headroom: f64,
    headroom_read_at: Option<Instant>,
    /// Tests set the headroom themselves.
    fixed: bool,
}

// Core Image contexts and filters may be used from any one thread at a time; the capture
// callback runs them on its own queue, one frame after another.
unsafe impl Send for ToneMapper {}

impl ToneMapper {
    pub fn new(width: u32, height: u32) -> Result<ToneMapper, String> {
        unsafe {
            let context = CIContext::contextWithOptions(None);
            let pool = CVPixelBufferPool::create(width as usize, height as usize, u32::from_be_bytes(*b"420f"), 0)
                .map_err(|e| format!("frame pool: {e}"))?;
            let srgb = CGColorSpace::with_name(Some(kCGColorSpaceSRGB)).ok_or("no sRGB color space")?;
            #[allow(deprecated)]
            let kernel = CIColorKernel::kernelWithString(&NSString::from_str(MAP))
                .ok_or("Core Image did not take the mapping kernel")?;
            let apple = CIFilter::filterWithName(&NSString::from_str("CIToneMapHeadroom"))
                .ok_or("Core Image has no CIToneMapHeadroom (needs macOS 15)")?;
            Ok(ToneMapper { context, kernel, apple, pool, srgb, headroom: 1.0, headroom_read_at: None, fixed: false })
        }
    }

    /// Maps one HDR capture into a new normal-range 4:2:0 frame (BT.709, full range).
    pub fn map(&mut self, hdr: &objc2_core_video::CVPixelBuffer) -> Option<CVPixelBuffer> {
        self.read_headroom();
        let out = self.pool.create_pixel_buffer().ok()?;
        unsafe {
            // Tag the frame as BT.709 (HD video colors): Core Image then converts RGB to
            // YCbCr with that formula, the one the encoder and the viewer use.
            let out_ref = &*(out.as_ptr() as *const objc2_core_video::CVPixelBuffer);
            for (key, value) in [
                (kCVImageBufferYCbCrMatrixKey, kCVImageBufferYCbCrMatrix_ITU_R_709_2),
                (kCVImageBufferColorPrimariesKey, kCVImageBufferColorPrimaries_ITU_R_709_2),
                (kCVImageBufferTransferFunctionKey, kCVImageBufferTransferFunction_ITU_R_709_2),
            ] {
                #[allow(deprecated)]
                objc2_core_video::CVBufferSetAttachment(out_ref, key, value, CVAttachmentMode::ShouldPropagate);
            }
            let image = CIImage::imageWithCVPixelBuffer(hdr);
            let extent = image.extent();
            let image_object: &AnyObject = &image;
            let filter = &self.apple;
            filter.setValue_forKey(Some(image_object), &NSString::from_str("inputImage"));
            let source = NSNumber::new_f64(self.headroom.max(1.0));
            filter.setValue_forKey(Some(&source), &NSString::from_str("inputSourceHeadroom"));
            let t = crate::tone::current(); // in tone::PARAMS order
            let target = NSNumber::new_f64(t[0]);
            filter.setValue_forKey(Some(&target), &NSString::from_str("inputTargetHeadroom"));
            let apple = filter.outputImage();
            // Drop our reference to the input picture inside the filter.
            filter.setValue_forKey(None, &NSString::from_str("inputImage"));
            let apple = apple?;
            let n: Vec<_> = t[1..].iter().map(|v| NSNumber::new_f64(*v)).collect();
            let mut args: Vec<&AnyObject> = vec![&image, &apple];
            args.extend(n.iter().map(|v| -> &AnyObject { v }));
            let mapped = self.kernel.applyWithExtent_arguments(extent, &NSArray::from_slice(&args))?;
            let out_ptr = std::ptr::NonNull::new(out.as_ptr() as *mut objc2_core_video::CVPixelBuffer)?;
            self.context.render_toCVPixelBuffer_bounds_colorSpace(&mapped, out_ptr.as_ref(), extent, Some(&self.srgb));
        }
        Some(out)
    }

    /// The screen's current HDR brightness range, read twice a second.
    fn read_headroom(&mut self) {
        if self.fixed || self.headroom_read_at.is_some_and(|at| at.elapsed().as_millis() < 500) {
            return;
        }
        self.headroom_read_at = Some(Instant::now());
        unsafe {
            let screen: Option<Retained<AnyObject>> = msg_send![class!(NSScreen), mainScreen];
            if let Some(screen) = screen {
                let value: f64 = msg_send![&*screen, maximumExtendedDynamicRangeColorComponentValue];
                if value.is_finite() && value >= 1.0 {
                    self.headroom = value;
                }
            }
        }
    }

    pub fn headroom(&self) -> f64 {
        self.headroom
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_video::kCVImageBufferCGColorSpaceKey;

    /// f32 -> IEEE half float bits (normal values only; enough for test colors).
    fn half(v: f32) -> u16 {
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
        let mantissa = ((bits >> 13) & 0x3ff) as u16;
        if v == 0.0 { 0 } else { sign | ((exp as u16) << 10) | mantissa }
    }

    /// A made-up HDR picture: left half normal pink, right half the same pink 4x brighter
    /// (an HDR highlight). Cut off at white, the right half would turn white. Mapped, it must
    /// stay pink. Also reports how long one 3024x1964 frame takes.
    #[test]
    fn hdr_pink_stays_pink() {
        // The base look (exposure +0.6) pushes very bright HDR colors to white; Highlights -1
        // brings them back. Index 3: "highlights" in tone::PARAMS.
        crate::tone::set(3, -1.0);
        let (w, h) = (3024usize, 1964usize);
        let hdr = CVPixelBuffer::create(w, h, u32::from_be_bytes(*b"RGhA")).expect("hdr buffer");
        {
            let mut guard = hdr.lock_read_write().expect("lock");
            let row = guard.bytes_per_row();
            let base = guard.base_address_mut().expect("base");
            for y in 0..h {
                for x in 0..w {
                    let scale = if x < w / 2 { 1.0 } else { 4.0 };
                    let rgba = [1.0 * scale, 0.45 * scale, 0.6 * scale, 1.0];
                    for (c, v) in rgba.iter().enumerate() {
                        let at = y * row + x * 8 + c * 2;
                        unsafe { base.add(at).cast::<u16>().write_unaligned(half(*v)) };
                    }
                }
            }
        }
        let space = CGColorSpace::with_name(Some(unsafe { objc2_core_graphics::kCGColorSpaceExtendedLinearDisplayP3 }))
            .expect("color space");
        let hdr_ref = unsafe { &*(hdr.as_ptr() as *const objc2_core_video::CVPixelBuffer) };
        #[allow(deprecated)]
        unsafe {
            objc2_core_video::CVBufferSetAttachment(hdr_ref, kCVImageBufferCGColorSpaceKey, &space, CVAttachmentMode::ShouldPropagate)
        };

        let mut mapper = ToneMapper::new(w as u32, h as u32).expect("tone mapper");
        mapper.headroom = 4.0;
        mapper.fixed = true;
        let out = mapper.map(hdr_ref).expect("mapped");
        let began = Instant::now();
        for _ in 0..20 {
            mapper.map(hdr_ref).expect("mapped");
        }
        println!("tone map: {:.2} ms per frame", began.elapsed().as_secs_f64() * 1000.0 / 20.0);

        let guard = out.lock_read_only().expect("lock out");
        let luma = guard.base_address_of_plane(0).unwrap();
        let chroma = guard.base_address_of_plane(1).unwrap();
        let (luma_row, chroma_row) = (guard.bytes_per_row_of_plane(0), guard.bytes_per_row_of_plane(1));
        let sample = |x: usize| unsafe {
            let y_value = *luma.add((h / 2) * luma_row + x);
            let at = (h / 4) * chroma_row + (x / 2) * 2;
            (y_value, *chroma.add(at), *chroma.add(at + 1))
        };
        let (normal, bright) = (sample(w / 4), sample(3 * w / 4));
        println!("normal pink Y,Cb,Cr = {normal:?}; bright pink = {bright:?}");
        assert!(bright.2 > 140, "bright pink lost its color (cut off to white): {bright:?}");
        assert!(bright.0 > normal.0, "bright pink is not brighter than normal pink");
    }

    /// The capture's case: frames from a small pool, mapped on a thread of our own. Each input
    /// buffer must go back to its pool, or capture stalls after a few frames.
    #[test]
    fn mapping_returns_input_buffers() {
        let handle = std::thread::spawn(|| {
            let (w, h) = (640usize, 360usize);
            let inputs = CVPixelBufferPool::create(w, h, u32::from_be_bytes(*b"RGhA"), 3).expect("pool");
            let mut mapper = ToneMapper::new(w as u32, h as u32).expect("tone mapper");
            mapper.fixed = true;
            for i in 0..50 {
                let input = inputs.create_pixel_buffer().unwrap_or_else(|e| panic!("pool empty at frame {i}: {e}"));
                let ptr = input.as_ptr() as *const objc2_core_video::CVPixelBuffer;
                let out = objc2::rc::autoreleasepool(|_| mapper.map(unsafe { &*ptr }));
                assert!(out.is_some(), "frame {i} not mapped");
            }
        });
        handle.join().expect("mapping thread");
    }
}

