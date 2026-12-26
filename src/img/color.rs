//! Colour profiles: sRGB detection and conversion through Little CMS.

use lcms2::{ColorSpaceSignature, InfoType, Intent, Locale, PixelFormat, Profile, Transform};

use super::pix::Pix;

/// The colour space an ICC profile describes ('RGB ', 'GRAY', 'CMYK', ...), from its header.
pub fn icc_space(icc: &[u8]) -> Option<[u8; 4]> {
    icc.get(16..20).map(|b| [b[0], b[1], b[2], b[3]])
}

pub fn is_srgb(icc: Option<&[u8]>) -> bool {
    let Some(icc) = icc else { return true };
    match Profile::new_icc(icc) {
        Ok(p) => p
            .info(InfoType::Description, Locale::none())
            .map(|d| d.to_lowercase().contains("srgb"))
            .unwrap_or(true),
        Err(_) => true,
    }
}

/// Convert RGB/RGBA pixels into sRGB so a format without ICC support keeps correct colours.
/// Returns the profile that still applies (None after a successful conversion).
pub fn to_srgb(pix: Pix, icc: Option<Vec<u8>>) -> (Pix, Option<Vec<u8>>) {
    let Some(icc_bytes) = icc else { return (pix, None) };
    if is_srgb(Some(&icc_bytes)) {
        return (pix, None);
    }
    let Ok(src) = Profile::new_icc(&icc_bytes) else {
        return (pix, Some(icc_bytes));
    };
    let dst = Profile::new_srgb();
    match (pix.ch, src.color_space()) {
        (3, ColorSpaceSignature::RgbData) => {
            let Ok(t) = Transform::<[u8; 3], [u8; 3]>::new(&src, PixelFormat::RGB_8, &dst, PixelFormat::RGB_8, Intent::Perceptual) else {
                return (pix, Some(icc_bytes));
            };
            let mut pix = pix;
            let px: &mut [[u8; 3]] = bytemuck_cast_mut(&mut pix.data);
            t.transform_in_place(px);
            (pix, None)
        }
        (4, ColorSpaceSignature::RgbData) => {
            let Ok(t) = Transform::<[u8; 4], [u8; 4]>::new(&src, PixelFormat::RGBA_8, &dst, PixelFormat::RGBA_8, Intent::Perceptual) else {
                return (pix, Some(icc_bytes));
            };
            let mut pix = pix;
            let px: &mut [[u8; 4]] = bytemuck_cast_mut(&mut pix.data);
            t.transform_in_place(px);
            (pix, None)
        }
        (1, ColorSpaceSignature::GrayData) | (2, ColorSpaceSignature::GrayData) => {
            // A grey profile on grey pixels: expand to RGB through the profile.
            let alpha = pix.ch == 2;
            let gray: Vec<u8> = pix.data.chunks_exact(pix.ch as usize).map(|p| p[0]).collect();
            let Ok(t) = Transform::<u8, [u8; 3]>::new(&src, PixelFormat::GRAY_8, &dst, PixelFormat::RGB_8, Intent::Perceptual) else {
                return (pix, Some(icc_bytes));
            };
            let mut rgb = vec![[0u8; 3]; gray.len()];
            t.transform_pixels(&gray, &mut rgb);
            let mut out = Pix::new(pix.w, pix.h, if alpha { 4 } else { 3 });
            for (i, c) in rgb.iter().enumerate() {
                if alpha {
                    out.data[i * 4..i * 4 + 3].copy_from_slice(c);
                    out.data[i * 4 + 3] = pix.data[i * 2 + 1];
                } else {
                    out.data[i * 3..i * 3 + 3].copy_from_slice(c);
                }
            }
            (out, None)
        }
        _ => (pix, Some(icc_bytes)),
    }
}

/// CMYK (as stored, 0 = no ink) to sRGB through the embedded profile.
pub fn cmyk_to_srgb(cmyk: &[u8], w: u32, h: u32, icc: &[u8]) -> Option<Pix> {
    let src = Profile::new_icc(icc).ok()?;
    if src.color_space() != ColorSpaceSignature::CmykData {
        return None;
    }
    let dst = Profile::new_srgb();
    let t = Transform::<[u8; 4], [u8; 3]>::new(&src, PixelFormat::CMYK_8, &dst, PixelFormat::RGB_8, Intent::Perceptual).ok()?;
    let px: &[[u8; 4]] = bytemuck_cast(cmyk);
    let mut out = vec![[0u8; 3]; px.len()];
    t.transform_pixels(px, &mut out);
    Some(Pix {
        w,
        h,
        ch: 3,
        data: out.into_iter().flatten().collect(),
    })
}

fn bytemuck_cast_mut<const N: usize>(v: &mut [u8]) -> &mut [[u8; N]] {
    let len = v.len() / N;
    // SAFETY: [u8; N] has alignment 1 and the length is truncated to whole pixels.
    unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut [u8; N], len) }
}

fn bytemuck_cast<const N: usize>(v: &[u8]) -> &[[u8; N]] {
    let len = v.len() / N;
    // SAFETY: as above.
    unsafe { std::slice::from_raw_parts(v.as_ptr() as *const [u8; N], len) }
}
