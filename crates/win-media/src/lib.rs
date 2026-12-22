//! Windows media for the app. The Windows parts are empty on other systems.
//!
//! Host: screen capture (`capture`) and sound loopback (`audio`) -> hardware H.264 or H.265
//! encoder (`Encoder`, Media Foundation). Viewer: Annex B bytes -> Microsoft's H.264 or H.265
//! decoder (`Decoder`, the GPU's video unit; software if the GPU setup fails) -> BGRA.
//!
//! `Codec`, `strip_delimiters` and `nv12_to_bgra` build everywhere so they can be tested on
//! the Mac.

#[cfg(windows)]
pub mod audio;
#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
mod encoder;
#[cfg(windows)]
mod gpu;
#[cfg(windows)]
mod gpu_copy;
#[cfg(windows)]
mod media_foundation;
#[cfg(windows)]
pub mod overlay;
#[cfg(windows)]
pub mod picker;
#[cfg(windows)]
pub mod process;
#[cfg(windows)]
pub use encoder::Encoder;
#[cfg(windows)]
pub use gpu::{SharedPicture, Texture};
#[cfg(windows)]
pub use media_foundation::{Decoder, Picture};

/// The video formats the encoder and decoder use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

impl Codec {
    /// The codec of a keyframe, from its first part: H.264 starts with an SPS, H.265 with a
    /// VPS. None for other frames. `annex_b`: 0 0 0 1 (or 0 0 1) before each part.
    pub fn of_keyframe(annex_b: &[u8]) -> Option<Codec> {
        let start = annex_b.windows(3).position(|w| w == [0, 0, 1])? + 3;
        let header = *annex_b.get(start)?;
        // H.265 VPS: both header bytes (type 32, layer 0, temporal id 1). The type bits alone
        // also match H.264 parts such as 0x41.
        if header == 0x40 && annex_b.get(start + 1) == Some(&0x01) {
            Some(Codec::H265)
        } else if header & 0x1F == 7 {
            Some(Codec::H264)
        } else {
            None
        }
    }
}

/// NV12 -> BGRA, BT.709 full range (what the Mac encoder sends). Uses 4 threads.
/// NV12: a full-size plane of Y (brightness), then a half-size plane of U,V pairs (color).
pub fn nv12_to_bgra(nv12: &[u8], pitch: usize, plane_height: usize, width: usize, height: usize, out: &mut [u8]) {
    let (luma, chroma) = nv12.split_at(pitch * plane_height);
    let rows_per_band = height.div_ceil(4).next_multiple_of(2);
    std::thread::scope(|scope| {
        for (band, out_band) in out.chunks_mut(rows_per_band * width * 4).enumerate() {
            scope.spawn(move || {
                let first_row = band * rows_per_band;
                for (i, out_row) in out_band.chunks_exact_mut(width * 4).enumerate() {
                    let y = first_row + i;
                    let luma_row = &luma[y * pitch..];
                    let chroma_row = &chroma[(y / 2) * pitch..];
                    for x in 0..width {
                        let l = luma_row[x] as i32;
                        let u = chroma_row[x & !1] as i32 - 128;
                        let v = chroma_row[(x & !1) + 1] as i32 - 128;
                        // Fixed-point BT.709: R = Y + 1.5748 V, G = Y - 0.1873 U - 0.4681 V,
                        // B = Y + 1.8556 U (factors x 256).
                        let r = l + ((403 * v) >> 8);
                        let g = l - ((48 * u + 120 * v) >> 8);
                        let b = l + ((475 * u) >> 8);
                        let px = &mut out_row[x * 4..x * 4 + 4];
                        px[0] = b.clamp(0, 255) as u8;
                        px[1] = g.clamp(0, 255) as u8;
                        px[2] = r.clamp(0, 255) as u8;
                        px[3] = 255;
                    }
                }
            });
        }
    });
}

/// Annex B without access unit delimiters (H.264 type 9, H.265 type 35).
pub fn strip_delimiters(codec: Codec, annex_b: &[u8]) -> Vec<u8> {
    let starts: Vec<usize> = (0..annex_b.len().saturating_sub(2))
        .filter(|&i| annex_b[i..i + 3] == [0, 0, 1])
        .collect();
    let mut out = Vec::with_capacity(annex_b.len());
    for (n, &start) in starts.iter().enumerate() {
        // The part runs from its 0 0 1 to the next part's start code (which may have a 4th 0).
        let mut end = starts.get(n + 1).copied().unwrap_or(annex_b.len());
        if n + 1 < starts.len() && end > 0 && annex_b[end - 1] == 0 {
            end -= 1;
        }
        let header = annex_b.get(start + 3).copied().unwrap_or(0);
        let kind = match codec {
            Codec::H264 => header & 0x1F,
            Codec::H265 => (header >> 1) & 0x3F,
        };
        let delimiter = match codec {
            Codec::H264 => 9,
            Codec::H265 => 35,
        };
        if kind != delimiter {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&annex_b[start + 3..end]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_delimiters_keeps_other_parts() {
        // H.264: delimiter (9), SPS (7), slice (5).
        let h264 = [0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x65, 3, 4];
        assert_eq!(strip_delimiters(Codec::H264, &h264), [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x65, 3, 4]);
        assert_eq!(Codec::of_keyframe(&strip_delimiters(Codec::H264, &h264)), Some(Codec::H264));
        // H.265: delimiter (35 -> 0x46 0x01), VPS (32 -> 0x40 0x01).
        let h265 = [0, 0, 0, 1, 0x46, 0x01, 0x50, 0, 0, 0, 1, 0x40, 0x01, 9];
        assert_eq!(strip_delimiters(Codec::H265, &h265), [0, 0, 0, 1, 0x40, 0x01, 9]);
    }

    #[test]
    fn codec_of_keyframe() {
        assert_eq!(Codec::of_keyframe(&[0, 0, 0, 1, 0x40, 0x01, 0x0c]), Some(Codec::H265)); // VPS
        assert_eq!(Codec::of_keyframe(&[0, 0, 0, 1, 0x67, 0x64, 0x00]), Some(Codec::H264)); // SPS
        assert_eq!(Codec::of_keyframe(&[0, 0, 0, 1, 0x02, 0x01]), None); // H.265 delta slice
        assert_eq!(Codec::of_keyframe(&[0, 0, 0, 1, 0x41, 0x9a]), None); // H.264 delta slice
    }

    /// A 4x4 picture with a 6-byte row pitch: grey on the left, pure red on the right.
    #[test]
    fn nv12_grey_and_red() {
        let (pitch, plane_height, width, height) = (6, 4, 4, 4);
        let mut nv12 = vec![0u8; pitch * plane_height * 3 / 2];
        for y in 0..4 {
            nv12[y * pitch..y * pitch + 4].copy_from_slice(&[128, 128, 54, 54]); // Y
        }
        let chroma = pitch * plane_height;
        for y in 0..2 {
            // (U, V) pairs: grey = (128, 128), red in BT.709 full range ~ (99, 255)
            nv12[chroma + y * pitch..chroma + y * pitch + 4].copy_from_slice(&[128, 128, 99, 255]);
        }
        let mut out = vec![0u8; width * height * 4];
        nv12_to_bgra(&nv12, pitch, plane_height, width, height, &mut out);
        for row in out.chunks_exact(width * 4) {
            assert_eq!(&row[0..4], &[128, 128, 128, 255], "grey");
            let (b, g, r) = (row[8], row[9], row[10]);
            assert!(r > 240 && g < 15 && b < 15, "red, got b={b} g={g} r={r}");
        }
    }
}
